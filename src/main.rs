use clap::Parser;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tg::bot_api;
use tg::cli::{Cli, Command};
use tg::client::TdLibClient;
use tg::commands::{
    auth_status, block, chats, delete_chat, download, groups, leave_chat, mark_read, mark_unread,
    message, messages, react, report_chat, search, send, serve, sync, unread, user, whoami,
};
use tg::credentials::{self, ApiCredentials, BotEntry, CredentialsFile};
use tg::error::{Result, TgError};
use tg::output::{
    BlockResult, ChatActResult, ChatInfo, ContactInfo, DownloadReport, DownloadStatus, MessageInfo,
    OutputFormat, ReactResult, SendResult, UserInfo, print_chats_table, print_contacts_table,
    print_error, print_list, print_messages_table, print_output, print_success,
};
use tg::resolve;
use tg::serve_client;
use tg::user_profile::UserProfile;
use tokio::net::UnixStream;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let format = OutputFormat::from_json_flag(cli.json);

    if let Err(e) = run(cli.command, format).await {
        print_error(&e.to_string());
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

async fn run(mut command: Command, format: OutputFormat) -> Result<()> {
    let data_dir = credentials::tg_data_dir();

    // Resolve the send message body (from --message or stdin) once, up front, so
    // every downstream path (bot HTTP, serve proxy, in-process) sees a concrete
    // value. Done before any network/auth work so a missing message fails fast.
    if let Command::Send(ref mut args) = command {
        args.message = Some(send::resolve_message(args.message.take())?);
    }

    // Auth subcommands that don't need TDLib at all.
    if let Command::Auth(ref args) = command {
        match args.subcommand {
            Some(tg::cli::AuthSubcommand::Bot(ref bot_args)) => {
                return run_auth_bot(bot_args, &data_dir).await;
            }
            Some(tg::cli::AuthSubcommand::Status) => {
                let status = auth_status::build_auth_status(&data_dir)?;
                print_output(format, &status);
                return Ok(());
            }
            None => {
                // Interactive auth — refuse if `tg serve` is up, since both
                // want exclusive access to the TDLib on-disk database.
                if serve_client::is_running().await {
                    return Err(TgError::Other(
                        "tg auth: cannot run while `tg serve` is active. Stop the serve process and retry."
                            .to_string(),
                    ));
                }
            }
        }
    }

    // Bot sends use the HTTP API, never TDLib — bypass the proxy entirely.
    if let Command::Send(ref args) = command
        && args.send_as.is_some()
    {
        return run_bot_send(args, &data_dir, format).await;
    }

    // Serve owns the TDLib client and handles its own lifecycle.
    if matches!(command, Command::Serve) {
        let api_credentials = credentials::load_credentials_for_non_auth(&data_dir)?;
        let client = TdLibClient::new(api_credentials.api_id, api_credentials.api_hash)?;
        return serve::run(client).await;
    }

    // Stream is socket-only, with no in-process fallback: TDLib's updates are
    // `tg serve`'s to hand out, and a fallback would open a second TDLib client
    // on the database serve holds.
    if matches!(command, Command::Stream) {
        let stream = serve_client::connect()
            .await
            .map_err(|e| TgError::Other(format!("tg stream needs a running `tg serve`: {e}")))?;
        let end = serve_client::stream(
            stream,
            &mut tokio::io::stdout(),
            serve_client::stdin_closed(),
        )
        .await?;
        if end == serve_client::StreamEnd::StdinClosed {
            // Silent for a consumer that has gone; says why for a human who
            // ran `tg stream < /dev/null`.
            eprintln!("tg stream: stdin closed, stopping (keep stdin open to keep streaming)");
        }
        return Ok(());
    }

    // Try the warm serve socket first. If unreachable, fall through to the
    // in-process path so existing usage keeps working with no server up.
    let is_auth = matches!(&command, Command::Auth(a) if a.subcommand.is_none());
    if !is_auth && let Some(stream) = serve_client::try_connect().await {
        return route_via_serve(command, stream, format).await;
    }

    let api_credentials = if is_auth {
        match credentials::try_load_credentials_for_auth(&data_dir) {
            Some((creds, _)) => creds,
            None => credentials::prompt_credentials()?,
        }
    } else {
        credentials::load_credentials_for_non_auth(&data_dir)?
    };

    let pre_auth_storage = if is_auth {
        Some(check_auth_storage(&data_dir, &api_credentials))
    } else {
        None
    };
    let should_run_auth_flow = pre_auth_storage
        .map(|status| !status.all_stored())
        .unwrap_or(true);

    let mut client = TdLibClient::new(api_credentials.api_id, api_credentials.api_hash.clone())?;
    let result = if is_auth && !should_run_auth_flow {
        Ok(())
    } else {
        run_command(&mut client, command, format).await
    };

    // Always shut down the client gracefully
    client.shutdown().await;

    if is_auth {
        result?;

        if !should_run_auth_flow {
            println!("Already authenticated.");
            return Ok(());
        }

        // Keep credentials alongside session data after successful auth.
        credentials::save_credentials(&api_credentials, &data_dir)?;
        let post_auth_storage = check_auth_storage(&data_dir, &api_credentials);
        if !post_auth_storage.all_stored() {
            return Err(TgError::Other(
                "Authentication completed but failed to persist API credentials/session data"
                    .to_string(),
            ));
        }

        println!("Authenticated successfully!");
        return Ok(());
    }

    result
}

/// Forward a command to a running `tg serve` over an already-connected socket
/// and render the response locally.
async fn route_via_serve(command: Command, stream: UnixStream, format: OutputFormat) -> Result<()> {
    match command {
        Command::Whoami => {
            let info: UserInfo =
                serve_client::send_request(stream, "whoami", whoami::WhoamiRequest::default())
                    .await?;
            print_output(format, &info);
        }
        Command::Chats(args) => {
            let req = chats::ChatsRequest::from(args);
            let chats: Vec<ChatInfo> = serve_client::send_request(stream, "chats", req).await?;
            render_chat_list(format, &chats);
        }
        Command::Groups(args) => {
            let req = groups::GroupsRequest::from(args);
            let groups: Vec<ChatInfo> = serve_client::send_request(stream, "groups", req).await?;
            render_chat_list(format, &groups);
        }
        Command::Unread(args) => {
            let req = unread::UnreadRequest::from(args);
            let unread: Vec<ChatInfo> = serve_client::send_request(stream, "unread", req).await?;
            render_chat_list(format, &unread);
        }
        Command::Search(args) => {
            let req = search::SearchRequest::from(args);
            let contacts: Vec<ContactInfo> =
                serve_client::send_request(stream, "search", req).await?;
            match format {
                OutputFormat::Json => print_list(format, &contacts),
                OutputFormat::Plain => print_contacts_table(&contacts),
            }
        }
        Command::Messages(args) => {
            let req = messages::MessagesRequest::from(args);
            let msgs: Vec<MessageInfo> =
                serve_client::send_request(stream, "messages", req).await?;
            match format {
                OutputFormat::Json => print_list(format, &msgs),
                OutputFormat::Plain => print_messages_table(&msgs),
            }
        }
        Command::Message(args) => {
            let req = message::MessageRequest::from(args);
            let msg: MessageInfo = serve_client::send_request(stream, "message", req).await?;
            print_output(format, &msg);
        }
        Command::User(args) => {
            let req = user::UserRequest::from(args);
            let profile: UserProfile = serve_client::send_request(stream, "user", req).await?;
            print_output(format, &profile);
        }
        Command::Send(args) => {
            // Bot sends are filtered out before route_via_serve.
            let req = send::SendRequest::from(args);
            let result: SendResult = serve_client::send_request(stream, "send", req).await?;
            print_output(format, &result);
        }
        Command::React(args) => {
            let req = react::ReactRequest::from(args);
            let result: ReactResult = serve_client::send_request(stream, "react", req).await?;
            print_output(format, &result);
        }
        Command::Download(args) => {
            let mut req = download::DownloadRequest::from(args);
            // Resolve output_dir relative to the CLIENT's CWD before sending —
            // the server may have a different working directory.
            req.output_dir = absolutize(&req.output_dir);
            let report: DownloadReport =
                serve_client::send_request(stream, "download", req).await?;
            print_output(format, &report);
            match report.status {
                DownloadStatus::NoDownloadableMedia => {
                    return Err(TgError::Other(
                        "Selected message has no downloadable media".to_string(),
                    ));
                }
                DownloadStatus::Failed => {
                    return Err(TgError::Other("One or more downloads failed".to_string()));
                }
                _ => {}
            }
        }
        Command::MarkRead(args) => {
            let req = mark_read::MarkReadRequest::from(args);
            let _: serde_json::Value = serve_client::send_request(stream, "mark_read", req).await?;
            print_success("Chat marked as read");
        }
        Command::MarkUnread(args) => {
            let req = mark_unread::MarkUnreadRequest::from(args);
            let _: serde_json::Value =
                serve_client::send_request(stream, "mark_unread", req).await?;
            print_success("Chat marked as unread");
        }
        Command::DeleteChat(args) => {
            let req = delete_chat::DeleteChatRequest::from(args);
            let result: ChatActResult =
                serve_client::send_request(stream, "delete_chat", req).await?;
            print_output(format, &result);
        }
        Command::ReportChat(args) => {
            let req = report_chat::ReportChatRequest::from(args);
            let result: ChatActResult =
                serve_client::send_request(stream, "report_chat", req).await?;
            print_output(format, &result);
        }
        Command::Block(args) => {
            let req = block::BlockRequest::from(args);
            let result: BlockResult = serve_client::send_request(stream, "block", req).await?;
            print_output(format, &result);
        }
        Command::LeaveChat(args) => {
            let req = leave_chat::LeaveChatRequest::from(args);
            let result: ChatActResult =
                serve_client::send_request(stream, "leave_chat", req).await?;
            print_output(format, &result);
        }
        Command::Sync(args) => {
            let hwm = read_sync_hwm_from_stdin()?;
            let req = sync::SyncRequest {
                hwm,
                limit: args.limit,
                reconcile_days: args.reconcile_days,
                oldest_first: args.oldest_first,
                report_deleted: args.report_deleted,
            };
            let results: HashMap<String, sync::SyncResult> =
                serve_client::send_request(stream, "sync", req).await?;
            println!("{}", serde_json::to_string_pretty(&results).unwrap());
            let has_errors = results
                .values()
                .any(|r| matches!(r, sync::SyncResult::Error { .. }));
            if has_errors {
                return Err(TgError::Other(
                    "One or more chats failed to sync".to_string(),
                ));
            }
        }
        Command::Serve | Command::Stream | Command::Auth(_) => {
            unreachable!("Serve, Stream and Auth are routed before route_via_serve")
        }
    }
    Ok(())
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn render_chat_list(format: OutputFormat, chats: &[ChatInfo]) {
    match format {
        OutputFormat::Json => print_list(format, chats),
        OutputFormat::Plain => print_chats_table(chats),
    }
}

fn read_sync_hwm_from_stdin() -> Result<HashMap<String, i64>> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| TgError::Other(format!("Failed to read stdin: {e}")))?;
    let parsed: HashMap<String, i64> =
        serde_json::from_str(&buf).map_err(|e| TgError::Other(format!("Invalid JSON: {e}")))?;
    for k in parsed.keys() {
        if k.parse::<i64>().is_err() {
            return Err(TgError::Other(format!("Invalid chat ID: {k}")));
        }
    }
    Ok(parsed)
}

async fn run_auth_bot(args: &tg::cli::AuthBotArgs, data_dir: &std::path::Path) -> Result<()> {
    let token = match &args.token {
        Some(t) => t.clone(),
        None => {
            use std::io::{self, BufRead, Write};
            print!("Enter bot token (from @BotFather): ");
            io::stdout().flush().ok();
            io::stdin()
                .lock()
                .lines()
                .next()
                .ok_or_else(|| TgError::Other("Failed to read bot token".to_string()))?
                .map_err(|e| TgError::Other(e.to_string()))?
                .trim()
                .to_string()
        }
    };

    if token.is_empty() {
        return Err(TgError::Other("Bot token cannot be empty".to_string()));
    }

    let bot_user = bot_api::get_me(&token).await?;
    let username = bot_user
        .username
        .ok_or_else(|| TgError::Other("Bot has no username".to_string()))?;

    let bot_entry = BotEntry {
        id: bot_user.id,
        username: username.clone(),
        token,
    };

    let mut creds_file =
        credentials::load_credentials_file(data_dir).unwrap_or_else(|_| CredentialsFile {
            api_id: 0,
            api_hash: String::new(),
            user: None,
            bots: Vec::new(),
            known_contacts: Vec::new(),
        });

    creds_file.upsert_bot(bot_entry);
    credentials::save_credentials_file(&creds_file, data_dir)?;

    println!(
        "Bot @{} (ID: {}) authenticated successfully!",
        username, bot_user.id
    );
    Ok(())
}

async fn run_bot_send(
    args: &tg::cli::SendArgs,
    data_dir: &std::path::Path,
    format: OutputFormat,
) -> Result<()> {
    // Validate first. Bot sends bypass TDLib entirely, so this path validates
    // the mode itself (the Bot API takes the same two literals natively) — and
    // it must happen before `resolve_recipient`, which cold-starts TDLib, hits
    // the network for an unknown @username and persists the result to
    // credentials.json. `plan_bot_send` hands back the recipient so the check
    // cannot be reordered behind that work.
    let (recipient, parse_mode) = send::plan_bot_send(args)?;

    let send_as = args.send_as.as_ref().unwrap();
    let creds_file = credentials::load_credentials_file(data_dir)?;

    // Find the bot
    let bot = if let Ok(id) = send_as.parse::<i64>() {
        creds_file.find_bot_by_id(id)
    } else {
        creds_file.find_bot_by_username(send_as)
    }
    .ok_or_else(|| TgError::Other(format!("Bot {send_as} not found. Run `tg auth bot` first.")))?
    .clone();

    let chat_id = resolve::resolve_recipient(recipient, &creds_file, data_dir).await?;

    let message = args
        .message
        .as_deref()
        .expect("send message must be resolved before run_bot_send");
    let message_id = bot_api::send_message(&bot.token, chat_id, message, parse_mode).await?;

    let result = SendResult::single(message_id, chat_id);
    print_output(format, &result);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct AuthStorageStatus {
    api_id_stored: bool,
    api_hash_stored: bool,
    session_stored: bool,
}

impl AuthStorageStatus {
    fn all_stored(self) -> bool {
        self.api_id_stored && self.api_hash_stored && self.session_stored
    }
}

fn check_auth_storage(data_dir: &Path, expected: &ApiCredentials) -> AuthStorageStatus {
    let mut api_id_stored = false;
    let mut api_hash_stored = false;

    let creds_path = credentials::credentials_file_path(data_dir);
    if let Ok(raw) = std::fs::read_to_string(creds_path)
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        api_id_stored = json
            .get("api_id")
            .and_then(|v| v.as_i64())
            .map(|id| id == expected.api_id as i64)
            .unwrap_or(false);
        api_hash_stored = json
            .get("api_hash")
            .and_then(|v| v.as_str())
            .map(|hash| hash == expected.api_hash)
            .unwrap_or(false);
    }

    let session_stored =
        dir_has_entries(&data_dir.join("db")) || dir_has_entries(&data_dir.join("files"));

    AuthStorageStatus {
        api_id_stored,
        api_hash_stored,
        session_stored,
    }
}

fn dir_has_entries(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => false,
    }
}

async fn run_command(
    client: &mut TdLibClient,
    command: Command,
    format: OutputFormat,
) -> Result<()> {
    match command {
        Command::Auth(_) => {
            tg::auth::authenticate(client).await?;
        }

        Command::Chats(args) => {
            client.start().await?;
            let chats = chats::handle(client, chats::ChatsRequest::from(args)).await?;
            render_chat_list(format, &chats);
        }

        Command::Groups(args) => {
            client.start().await?;
            let groups = groups::handle(client, groups::GroupsRequest::from(args)).await?;
            render_chat_list(format, &groups);
        }

        Command::Unread(args) => {
            client.start().await?;
            let unread = unread::list_unread(client, args.limit).await?;
            render_chat_list(format, &unread);
        }

        Command::Search(args) => {
            client.start().await?;
            let contacts = search::search_contacts(client, &args.query).await?;
            match format {
                OutputFormat::Json => print_list(format, &contacts),
                OutputFormat::Plain => print_contacts_table(&contacts),
            }
        }

        Command::Send(args) => {
            // --as bot sends are handled before run_command, so this is always user send.
            // The target ladder and parse-mode validation live in `send::handle`,
            // shared with the socket path so the two cannot diverge.
            client.start().await?;
            let result = send::handle(client, send::SendRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::Messages(args) => {
            client.start().await?;
            if args.since_utc.is_some() {
                client.wait_for_sync().await;
            }
            let target = if let Some(id) = args.chat {
                messages::ChatTarget::Id(id)
            } else {
                messages::ChatTarget::Name(args.name.unwrap())
            };

            let result = messages::get_messages(
                client,
                target,
                args.limit,
                args.since_utc.as_deref(),
                args.oldest_first,
            )
            .await?;
            if result.messages.is_empty()
                && let Some(ref since) = args.since_utc
            {
                eprintln!("No new messages in chat {} since {}", result.chat_id, since);
            }
            match format {
                OutputFormat::Json => print_list(format, &result.messages),
                OutputFormat::Plain => print_messages_table(&result.messages),
            }
        }

        Command::Message(args) => {
            client.start().await?;
            let msg = message::get_message(client, args.chat, args.message).await?;
            print_output(format, &msg);
        }

        Command::React(args) => {
            // Shared with the socket path, as `send` is, so the two cannot
            // diverge.
            client.start().await?;
            let result = react::handle(client, react::ReactRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::Download(args) => {
            client.start().await?;
            let report = download::download_message_media(
                client,
                args.chat,
                args.message,
                args.output_dir,
                args.priority,
            )
            .await?;
            print_output(format, &report);

            match report.status {
                DownloadStatus::NoDownloadableMedia => {
                    return Err(TgError::Other(
                        "Selected message has no downloadable media".to_string(),
                    ));
                }
                DownloadStatus::Failed => {
                    return Err(TgError::Other("One or more downloads failed".to_string()));
                }
                _ => {}
            }
        }

        Command::Whoami => {
            client.start().await?;
            let info = whoami::whoami(client).await?;
            print_output(format, &info);
        }

        Command::User(args) => {
            client.start().await?;
            let profile = user::handle(client, user::UserRequest::from(args)).await?;
            print_output(format, &profile);
        }

        Command::MarkRead(args) => {
            client.start().await?;
            let target = if let Some(id) = args.id {
                mark_read::ChatTarget::Id(id)
            } else {
                mark_read::ChatTarget::Name(args.name.unwrap())
            };

            mark_read::mark_as_read(client, target).await?;
            print_success("Chat marked as read");
        }

        Command::MarkUnread(args) => {
            client.start().await?;
            let target = if let Some(id) = args.id {
                mark_unread::ChatTarget::Id(id)
            } else {
                mark_unread::ChatTarget::Name(args.name.unwrap())
            };

            mark_unread::mark_as_unread(client, target).await?;
            print_success("Chat marked as unread");
        }

        Command::DeleteChat(args) => {
            // Shared with the socket path, as `react` is, so the two cannot
            // diverge.
            client.start().await?;
            let result =
                delete_chat::handle(client, delete_chat::DeleteChatRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::ReportChat(args) => {
            client.start().await?;
            let result =
                report_chat::handle(client, report_chat::ReportChatRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::Block(args) => {
            client.start().await?;
            let result = block::handle(client, block::BlockRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::LeaveChat(args) => {
            client.start().await?;
            let result =
                leave_chat::handle(client, leave_chat::LeaveChatRequest::from(args)).await?;
            print_output(format, &result);
        }

        Command::Sync(args) => {
            let mode = sync::SyncMode::new(args.reconcile_days, args.oldest_first)?;
            client.start().await?;
            client.wait_for_sync().await;

            let input = {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| TgError::Other(format!("Failed to read stdin: {e}")))?;
                buf
            };

            let hwm_map = sync::parse_hwm_input(&input).map_err(TgError::Other)?;
            let results =
                sync::sync_chats(client, hwm_map, args.limit, mode, args.report_deleted).await;

            let has_errors = results
                .values()
                .any(|r| matches!(r, sync::SyncResult::Error { .. }));

            // Always output JSON (machine-only command)
            println!("{}", serde_json::to_string_pretty(&results).unwrap());

            if has_errors {
                return Err(TgError::Other(
                    "One or more chats failed to sync".to_string(),
                ));
            }
        }

        Command::Serve | Command::Stream => {
            // Serve is handled at the top of `run()` because it owns the
            // TDLib client and its own shutdown lifecycle; Stream because it
            // must never reach an in-process client.
            unreachable!("Serve and Stream are handled at the top of run()");
        }
    }

    Ok(())
}
