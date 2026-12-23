//! `tg serve`'s own faults, sent to the address in [`ENV`] (since 0.26.0).
//!
//! What fails inside `tg serve` with nobody asking for it is a line on stderr. With the variable
//! set it is also one JSON document over HTTP, in the fault protocol's version 1 ([`Envelope`]).
//! Unset, which is everybody else's case, nothing is sent, kept or logged. Only `tg serve` starts
//! this: whoever runs another command reads its error.
//!
//! **Nothing of a person is in one.** A [`Fault`] takes no text from its caller: it is a literal
//! site, a kind made of tg's own types and numbers ([`Cause`]), and words written here.
//! `TgError`'s text carries names and ids, so it never goes in.
//!
//! **Nobody waits for it.** [`Faults::report`] counts the fault, writes one small file and
//! returns; one task sends. A failure repeated within ten minutes adds to a count, and what could
//! not be sent stays in a bounded folder and goes with the next report or start. There is no
//! timer and no retry. docs/architecture/serve.md, *Its own faults*, says what is a fault and
//! what is not.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::panic::Location;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::error::TgError;

/// The variable that names the address faults are sent to. Unset or empty: none are.
pub const ENV: &str = "TG_FAULTS_URL";

/// The most kinds of fault kept unsent, which is also the most one request may carry.
const KEEP: usize = 50;

/// How long repeats of a fault only add to its count.
const WINDOW: Duration = Duration::from_secs(10 * 60);

/// How long one request may take.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// How long `tg serve` gives a report still on its way when it ends.
pub const FINISH_TIMEOUT: Duration = Duration::from_secs(2);

/// The most occurrences one document may stand for.
const MAX_COUNT: u32 = 1_000_000;

/// Something of `tg serve`'s own that failed: every one there is. Each is made at one place in
/// tg's code, which its site names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The reaction poll stopped: something was read while it polled.
    PollDropped,
    /// The reaction poll stopped: a chat's read state could not be read after its poll.
    PollUnverified,
    /// The reaction poll ended with a chat it could not close.
    PollLeftOpen(Cause),
    /// A socket's path could not be made ready to bind.
    SocketUnprepared(Cause),
    /// A socket could not be bound.
    SocketUnbound(Cause),
    /// A connection could not be accepted.
    SocketNotAccepted(Cause),
    /// TDLib did not start.
    TdlibNotStarted(Cause),
    /// TDLib had reached Telegram and did not finish its sync in time.
    TdlibNotSynced,
    /// TDLib did not take the limit on the files it keeps.
    FilesNotLimited(Cause),
    /// TDLib closed while `tg serve` was running.
    TdlibClosed { logged_out: bool },
    /// The client was still held when `tg serve` ended, so TDLib was not closed.
    ClientNotReclaimed,
    /// A task panicked, at this place in tg's code if it was in tg's.
    Panicked(Task, Option<Place>),
}

impl Fault {
    /// Where it happened: `<area>.<operation>`, in the protocol's characters (`[a-z0-9._-]`).
    pub fn site(&self) -> &'static str {
        match self {
            Self::PollDropped | Self::PollUnverified => "reaction-poll.stop",
            Self::PollLeftOpen(_) => "reaction-poll.close",
            Self::SocketUnprepared(_) => "socket.prepare",
            Self::SocketUnbound(_) => "socket.bind",
            Self::SocketNotAccepted(_) => "socket.accept",
            Self::TdlibNotStarted(_) => "tdlib.start",
            Self::TdlibNotSynced => "tdlib.sync",
            Self::FilesNotLimited(_) => "tdlib.files",
            Self::TdlibClosed { .. } => "tdlib.close",
            Self::ClientNotReclaimed => "tdlib.reclaim",
            Self::Panicked(Task::ReactionPoll, _) => "reaction-poll.panic",
            Self::Panicked(Task::Connection, _) => "connection.panic",
            Self::Panicked(Task::Other, _) => "serve.panic",
        }
    }

    /// What kind of failure it was, in the protocol's characters (`[A-Za-z0-9._-]`). With the
    /// site it is what a receiver tells two faults apart by.
    fn kind(&self) -> String {
        match self {
            Self::PollDropped => "Dropped".to_string(),
            Self::PollUnverified => "Unverified".to_string(),
            Self::PollLeftOpen(cause)
            | Self::SocketUnprepared(cause)
            | Self::SocketUnbound(cause)
            | Self::SocketNotAccepted(cause)
            | Self::TdlibNotStarted(cause)
            | Self::FilesNotLimited(cause) => cause.kind(),
            Self::TdlibNotSynced => "TimedOut".to_string(),
            Self::TdlibClosed { logged_out: true } => "LoggedOut".to_string(),
            Self::TdlibClosed { logged_out: false } => "Closed".to_string(),
            Self::ClientNotReclaimed => "StillHeld".to_string(),
            Self::Panicked(..) => "Panic".to_string(),
        }
    }

    /// What it means, in tg's own words.
    fn detail(&self) -> String {
        let (words, cause) = match self {
            Self::PollDropped => (
                "The reaction poll stopped: something of a chat was read while it was polled. No \
                 group's reactions are polled until tg serve restarts.",
                None,
            ),
            Self::PollUnverified => (
                "The reaction poll stopped: a chat's read state could not be read after its \
                 messages were reported. No group's reactions are polled until tg serve restarts.",
                None,
            ),
            Self::PollLeftOpen(cause) => (
                "The reaction poll ended with a chat still open in TDLib, which refused to close \
                 it.",
                Some(cause),
            ),
            Self::SocketUnprepared(cause) => (
                "tg serve did not start: a socket's path could not be made ready.",
                Some(cause),
            ),
            Self::SocketUnbound(cause) => (
                "tg serve did not start: a socket could not be bound.",
                Some(cause),
            ),
            Self::SocketNotAccepted(cause) => (
                "tg serve could not accept a connection on one of its sockets.",
                Some(cause),
            ),
            Self::TdlibNotStarted(cause) => (
                "tg serve did not start: TDLib did not reach a signed-in session.",
                Some(cause),
            ),
            Self::TdlibNotSynced => (
                "TDLib had reached Telegram and did not finish its sync within the wait at tg \
                 serve's start, so the first answers may be stale.",
                None,
            ),
            Self::FilesNotLimited(cause) => (
                "TDLib did not take the limit on the files it keeps, so they grow until tg serve \
                 restarts and it does.",
                Some(cause),
            ),
            Self::TdlibClosed { logged_out: true } => (
                "TDLib logged out and closed while tg serve was running: the session was ended. \
                 Every request fails until tg auth has signed in again.",
                None,
            ),
            Self::TdlibClosed { logged_out: false } => (
                "TDLib closed by itself while tg serve was running. Every request fails until tg \
                 serve restarts.",
                None,
            ),
            Self::ClientNotReclaimed => (
                "tg serve ended while a task still held its client, so TDLib was not closed.",
                None,
            ),
            Self::Panicked(_, place) => {
                return match place {
                    Some(Place { module, line }) => format!(
                        "A task of tg serve panicked in {module}, line {line}. Its message is on \
                         tg serve's stderr."
                    ),
                    None => "A task of tg serve panicked outside tg's own code. Its message is on \
                             tg serve's stderr."
                        .to_string(),
                };
            }
        };
        match cause.and_then(|cause| cause.errno()) {
            Some(errno) => format!("{words} The system's error number was {errno}."),
            None => words.to_string(),
        }
    }
}

/// What kind of error ended something: its type in tg and the number beneath it, never its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A [`TgError`], by its variant's name.
    Tg(&'static str),
    /// An error TDLib answered, by its code.
    TdLib(i32),
    /// An error of the system's, with its number if it had one.
    Io(ErrorKind, Option<i32>),
}

impl Cause {
    fn kind(self) -> String {
        match self {
            Self::Tg(name) => name.to_string(),
            Self::TdLib(code) => format!("TdLib.{code}"),
            Self::Io(kind, _) => format!("Io.{kind:?}"),
        }
    }

    fn errno(self) -> Option<i32> {
        match self {
            Self::Io(_, errno) => errno,
            Self::Tg(_) | Self::TdLib(_) => None,
        }
    }
}

impl From<&std::io::Error> for Cause {
    fn from(e: &std::io::Error) -> Self {
        Self::Io(e.kind(), e.raw_os_error())
    }
}

impl From<&TgError> for Cause {
    /// Every variant is named, so a new one is a decision here.
    fn from(e: &TgError) -> Self {
        match e {
            TgError::NotAuthenticated => Self::Tg("NotAuthenticated"),
            TgError::AuthFailed(_) => Self::Tg("AuthFailed"),
            TgError::ChatNotFound(_) => Self::Tg("ChatNotFound"),
            TgError::ChatInaccessible(_) => Self::Tg("ChatInaccessible"),
            TgError::ContactNotFound(_) => Self::Tg("ContactNotFound"),
            TgError::InvalidPhoneNumber => Self::Tg("InvalidPhoneNumber"),
            TgError::CodeRequired => Self::Tg("CodeRequired"),
            TgError::PasswordRequired => Self::Tg("PasswordRequired"),
            TgError::TdLib(_) => Self::Tg("TdLib"),
            TgError::Io(e) => Self::from(e),
            TgError::Json(_) => Self::Tg("Json"),
            TgError::EnvVarMissing(_) => Self::Tg("EnvVarMissing"),
            TgError::Other(_) => Self::Tg("Other"),
            TgError::PartialSend { .. } => Self::Tg("PartialSend"),
            TgError::Refused { .. } => Self::Tg("Refused"),
            TgError::TdLibRefused { tdlib, .. } => Self::TdLib(tdlib.code),
        }
    }
}

/// A place in tg's own source, for a panic: the module and the line. Only [`Place::of`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    module: String,
    line: u32,
}

impl Place {
    /// `None` for a place in a dependency or the standard library, whose path is the machine's
    /// that built tg. Cargo compiles tg's own files by their path in the repository.
    fn of(location: &Location<'_>) -> Option<Self> {
        let module = location.file().strip_prefix("src/")?.strip_suffix(".rs")?;
        Some(Self {
            module: module.replace('/', "::"),
            line: location.line(),
        })
    }
}

/// Which task of `tg serve` a panic was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    ReactionPoll,
    Connection,
    /// Any other: `tg serve`'s own, or TDLib's receive loop, which is a thread.
    Other,
}

tokio::task_local! {
    /// The task that is running; `None` in the one that sends faults, whose own failure is a line
    /// on stderr and never another fault.
    static RUNNING: Option<Task>;
}

/// Run `work` as `task`, so a panic in it is reported as that task's.
pub async fn in_task<F: Future>(task: Task, work: F) -> F::Output {
    RUNNING.scope(Some(task), work).await
}

/// One document: what the fault protocol's version 1 calls an envelope. Its times are UTC, its
/// `count` how often the fault was seen from `first` to `last`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Envelope {
    v: u8,
    id: String,
    app: String,
    repo: String,
    site: String,
    kind: String,
    count: u32,
    first: String,
    last: String,
    build: String,
    platform: String,
    detail: String,
}

impl Envelope {
    fn new(fault: &Fault, now: String) -> Self {
        Self {
            v: 1,
            id: new_id(),
            app: "tg".to_string(),
            repo: "tg".to_string(),
            site: fault.site().to_string(),
            kind: fault.kind(),
            count: 1,
            first: now.clone(),
            last: now,
            build: env!("CARGO_PKG_VERSION").to_string(),
            platform: match std::env::consts::OS {
                "linux" => "Linux",
                "macos" => "macOS",
                other => other,
            }
            .to_string(),
            detail: fault.detail(),
        }
    }

    /// What names its fault, here and in the folder. No site or kind holds a `/`.
    fn name(&self) -> String {
        name(&self.site, &self.kind)
    }
}

fn name(site: &str, kind: &str) -> String {
    format!("{site}--{kind}")
}

/// A random UUID (version 4), from the keys the standard library draws for its hash maps.
fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let random = || RandomState::new().build_hasher().finish();
    let high = (random() & !0xf000) | 0x4000;
    let low = (random() & !(0b11 << 62)) | (0b10 << 62);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xffff,
        low >> 48,
        low & 0xffff_ffff_ffff
    )
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The receiver's answer: one result per document, in order.
#[derive(Deserialize)]
struct Answer {
    results: Vec<String>,
}

/// Where faults go and how much is kept of them.
#[derive(Debug, Clone)]
struct Settings {
    url: reqwest::Url,
    /// What is not sent yet, a file per kind of fault. Made with the first one.
    folder: PathBuf,
    keep: usize,
    window: Duration,
    send_timeout: Duration,
}

impl Settings {
    fn new(url: reqwest::Url, folder: PathBuf) -> Self {
        Self {
            url,
            folder,
            keep: KEEP,
            window: WINDOW,
            send_timeout: SEND_TIMEOUT,
        }
    }
}

/// What is known of one kind of fault.
#[derive(Default)]
struct Known {
    /// What the receiver has not taken yet.
    waiting: Option<Envelope>,
    /// When it was last sent or due to be: repeats within the window only count.
    asked: Option<Instant>,
}

struct Reporter {
    settings: Settings,
    /// Held for a moment, never across a request.
    known: Mutex<HashMap<String, Known>>,
    /// How many sends were asked for, and up to which one they are over.
    asked: watch::Sender<u64>,
    done: watch::Sender<u64>,
}

/// `tg serve`'s reporter of its own faults, or none ([`Faults::off`]), which does nothing at all.
#[derive(Clone, Default)]
pub struct Faults(Option<Arc<Reporter>>);

impl Faults {
    pub fn off() -> Self {
        Self(None)
    }

    pub fn is_on(&self) -> bool {
        self.0.is_some()
    }

    /// On when [`ENV`]'s `value` names an address, with what an earlier run could not send in
    /// `folder` sent first. A value that is no address leaves it off and says so: Telegram is not
    /// to go down over it. Must be called within the runtime that is to send.
    pub fn from_env(value: Option<&OsStr>, folder: PathBuf) -> Self {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return Self::off();
        };
        let url = value
            .to_str()
            .and_then(|v| reqwest::Url::parse(v).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https"));
        match url {
            Some(url) => Self::start(Settings::new(url, folder)),
            None => {
                eprintln!("tg serve: {ENV} is no http address; no fault is reported");
                Self::off()
            }
        }
    }

    fn start(settings: Settings) -> Self {
        // Straight to the address it was given: no proxy, and no redirect to another one.
        let http = match reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(settings.send_timeout)
            .build()
        {
            Ok(http) => http,
            Err(e) => {
                eprintln!("tg serve: no fault is reported: {}", e.without_url());
                return Self::off();
            }
        };
        let known = left_by_an_earlier_run(&settings);
        let reporter = Arc::new(Reporter {
            asked: watch::Sender::new(u64::from(!known.is_empty())),
            done: watch::Sender::new(0),
            known: Mutex::new(known),
            settings,
        });
        tokio::spawn(RUNNING.scope(None, reporter.clone().send_as_asked(http)));
        Self(Some(reporter))
    }

    /// Report a fault. Never fails, and waits on nothing but one small file.
    pub fn report(&self, fault: Fault) {
        if let Some(reporter) = &self.0
            && reporter.keep(fault)
        {
            reporter.asked.send_modify(|n| *n += 1);
        }
    }

    /// Report every panic of this process from here on, when it happens, after the hook there was
    /// has written its line.
    pub fn report_panics(&self) {
        if !self.is_on() {
            return;
        }
        let faults = self.clone();
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            before(panic);
            // Outside every task the runtime runs, TDLib's receive loop is one.
            let task = RUNNING.try_with(|task| *task).unwrap_or(Some(Task::Other));
            if let Some(task) = task {
                let place = panic.location().and_then(Place::of);
                faults.report(Fault::Panicked(task, place));
            }
        }));
    }

    /// `tg serve` is ending: write down what was only counted, and give a report still on its way
    /// at most `limit`. Returns at once when there is none.
    pub async fn finish(&self, limit: Duration) {
        let Some(reporter) = &self.0 else { return };
        reporter.write_all();
        let asked = *reporter.asked.borrow();
        let mut done = reporter.done.subscribe();
        // Not over in time: it stays in the folder for the next start.
        let _ = tokio::time::timeout(limit, done.wait_for(|n| *n >= asked)).await;
    }
}

/// What the folder holds, up to the bound. A file that cannot be read as a document is removed,
/// since no later run could read it either.
fn left_by_an_earlier_run(settings: &Settings) -> HashMap<String, Known> {
    let mut known = HashMap::new();
    let files = match std::fs::read_dir(&settings.folder) {
        Ok(files) => files,
        Err(e) if e.kind() == ErrorKind::NotFound => return known,
        Err(e) => {
            eprintln!(
                "tg serve: the faults kept by an earlier run could not be listed ({})",
                e.kind()
            );
            return known;
        }
    };
    let files = files
        .filter_map(|file| file.ok().map(|file| file.path()))
        .filter(|path| path.extension() == Some(OsStr::new("json")));
    for path in files {
        if known.len() >= settings.keep {
            break;
        }
        let envelope = std::fs::read(&path)
            .map_err(|e| e.kind().to_string())
            .and_then(|text| {
                serde_json::from_slice::<Envelope>(&text).map_err(|_| "no document".to_string())
            });
        match envelope {
            Ok(envelope) => {
                known.insert(
                    envelope.name(),
                    Known {
                        waiting: Some(envelope),
                        asked: None,
                    },
                );
            }
            Err(why) => {
                eprintln!("tg serve: a fault kept by an earlier run is dropped ({why})");
                if let Err(e) = std::fs::remove_file(&path) {
                    eprintln!("tg serve: and its file could not be removed ({})", e.kind());
                }
            }
        }
    }
    known
}

impl Reporter {
    /// What is known, also after a panic elsewhere: nothing done while it is held leaves it half
    /// changed.
    fn known(&self) -> MutexGuard<'_, HashMap<String, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count a fault and keep it. Whether it is to be sent now: not when it repeats one of the
    /// last window, nor when there is no room for it.
    fn keep(&self, fault: Fault) -> bool {
        let now = now();
        let mut known = self.known();
        let room = known.values().filter(|k| k.waiting.is_some()).count() < self.settings.keep;
        let known = known.entry(name(fault.site(), &fault.kind())).or_default();
        let due = known
            .asked
            .is_none_or(|at| at.elapsed() >= self.settings.window);
        if due {
            known.asked = Some(Instant::now());
        }
        match &mut known.waiting {
            Some(envelope) => {
                envelope.count = (envelope.count + 1).min(MAX_COUNT);
                envelope.last = now;
                // A repeat within the window is only counted: however fast something fails, it
                // costs the disk one write a window.
                if due {
                    self.write(envelope);
                }
            }
            None if !room => {
                if due {
                    eprintln!(
                        "tg serve: a fault is dropped, {} kinds of them wait to be sent already",
                        self.settings.keep
                    );
                }
                return false;
            }
            none => self.write(none.insert(Envelope::new(&fault, now))),
        }
        due
    }

    /// Write a document to the folder, whole or not at all.
    fn write(&self, envelope: &Envelope) {
        let folder = &self.settings.folder;
        let aside = folder.join(format!("{}.tmp", envelope.name()));
        let written = serde_json::to_vec(envelope)
            .map_err(std::io::Error::from)
            .and_then(|text| {
                std::fs::create_dir_all(folder)?;
                std::fs::write(&aside, text)?;
                std::fs::rename(&aside, self.file(&envelope.name()))
            });
        if let Err(e) = written {
            eprintln!(
                "tg serve: a fault could not be written down ({}); it is kept until tg serve ends",
                e.kind()
            );
        }
    }

    fn write_all(&self) {
        for known in self.known().values() {
            if let Some(envelope) = &known.waiting {
                self.write(envelope);
            }
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.settings.folder.join(format!("{name}.json"))
    }

    /// The one task that sends: everything kept, each time a report asks for it.
    async fn send_as_asked(self: Arc<Self>, http: reqwest::Client) {
        let mut asked = self.asked.subscribe();
        loop {
            let upto = *asked.borrow_and_update();
            if upto > *self.done.borrow() {
                self.send_kept(&http).await;
                self.done.send_replace(upto);
            }
            if asked.changed().await.is_err() {
                return;
            }
        }
    }

    /// Send everything kept, in one request. What is not answered stays for the next one.
    async fn send_kept(&self, http: &reqwest::Client) {
        let sent: Vec<Envelope> = self
            .known()
            .values_mut()
            .filter_map(|known| {
                let envelope = known.waiting.clone()?;
                known.asked = Some(Instant::now());
                Some(envelope)
            })
            .collect();
        if sent.is_empty() {
            return;
        }
        match self.post(http, &sent).await {
            Ok(results) => self.settle(&sent, &results),
            Err(why) => eprintln!(
                "tg serve: {} of its faults could not be sent ({why}); kept for the next report or \
                 start",
                sent.len()
            ),
        }
    }

    /// One request, and the receiver's result for each document. An error is in words that hold
    /// neither the address nor what was sent.
    async fn post(
        &self,
        http: &reqwest::Client,
        sent: &[Envelope],
    ) -> std::result::Result<Vec<String>, String> {
        let why = |e: reqwest::Error| {
            if e.is_timeout() {
                format!("no answer within {:?}", self.settings.send_timeout)
            } else if e.is_connect() {
                "no connection".to_string()
            } else {
                e.without_url().to_string()
            }
        };
        let answer = http
            .post(self.settings.url.clone())
            .json(&serde_json::json!({ "faults": sent }))
            .send()
            .await
            .map_err(why)?;
        if answer.status() != reqwest::StatusCode::ACCEPTED {
            return Err(format!("answered {}", answer.status().as_u16()));
        }
        let Answer { results } = answer.json().await.map_err(why)?;
        if results.len() != sent.len() {
            return Err(format!("{} results for them", results.len()));
        }
        Ok(results)
    }

    /// Let go of every document the receiver answered. One it calls invalid would be invalid
    /// again, so it goes too, with a line. What happened again meanwhile stays, as a new one.
    fn settle(&self, sent: &[Envelope], results: &[String]) {
        let mut known = self.known();
        for (sent, result) in sent.iter().zip(results) {
            if result.starts_with("invalid") {
                eprintln!("tg serve: a fault at {} was refused: {result}", sent.site);
            } else if result != "filed" {
                eprintln!("tg serve: a fault at {} is kept: {result}", sent.site);
                continue;
            }
            let Some(known) = known.get_mut(&sent.name()) else {
                continue;
            };
            let again = known
                .waiting
                .take()
                .map_or(0, |now| now.count.saturating_sub(sent.count));
            if again > 0 {
                let envelope = known.waiting.insert(Envelope {
                    id: new_id(),
                    count: again,
                    ..sent.clone()
                });
                self.write(envelope);
            } else if let Err(e) = std::fs::remove_file(self.file(&sent.name()))
                && e.kind() != ErrorKind::NotFound
            {
                eprintln!(
                    "tg serve: a sent fault's file could not be removed ({}); it is sent again at \
                     the next start",
                    e.kind()
                );
            }
        }
    }
}

/// A receiver of the fault protocol to test against: it takes one request a connection, holds
/// each document to the protocol's rules, and answers as the protocol says.
#[cfg(test)]
pub(crate) mod stand_in {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::{Faults, Settings};

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub enum Mood {
        Answers,
        /// Answers 503, as with a full inbox.
        Full,
        /// Takes the request and never answers it.
        Silent,
        /// Not there: nobody listens at its address.
        Down,
    }

    #[derive(Clone)]
    pub struct Receiver {
        pub url: reqwest::Url,
        mood: Arc<Mutex<Mood>>,
        /// The body of every request it answered 202, in order.
        taken: Arc<Mutex<Vec<String>>>,
        /// How many requests came at all.
        asked: Arc<Mutex<usize>>,
    }

    impl Receiver {
        pub async fn start(mood: Mood) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let receiver = Self {
                url: format!("http://127.0.0.1:{port}/v1/faults")
                    .parse()
                    .unwrap(),
                mood: Arc::new(Mutex::new(mood)),
                taken: Arc::default(),
                asked: Arc::default(),
            };
            if mood == Mood::Down {
                return receiver;
            }
            let serving = receiver.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serving.clone().answer(stream));
                }
            });
            receiver
        }

        async fn answer(self, mut stream: TcpStream) {
            let mut request = Vec::new();
            let body = loop {
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .expect("a request says how long it is");
                    if body.len() >= length {
                        assert!(head.starts_with("POST /v1/faults "), "{head}");
                        break body.to_string();
                    }
                }
                if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
                    return;
                }
            };
            *self.asked.lock().unwrap() += 1;
            let mood = *self.mood.lock().unwrap();
            let (status, answer) = match mood {
                Mood::Silent | Mood::Down => return std::future::pending().await,
                Mood::Full => (503, json!({"error": "the inbox is full"})),
                Mood::Answers => answer(&body),
            };
            if status == 202 {
                self.taken.lock().unwrap().push(body);
            }
            let answer = answer.to_string();
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 {status} -\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                )
                .await;
        }

        pub fn turn(&self, mood: Mood) {
            *self.mood.lock().unwrap() = mood;
        }

        pub fn asked(&self) -> usize {
            *self.asked.lock().unwrap()
        }

        /// Everything it took, as it came over the wire.
        pub fn raw(&self) -> String {
            self.taken.lock().unwrap().join("\n")
        }

        /// The documents of each request it took. Every one is valid, or the test fails.
        pub fn requests(&self) -> Vec<Vec<Value>> {
            self.taken
                .lock()
                .unwrap()
                .iter()
                .map(|body| {
                    let body: Value = serde_json::from_str(body).unwrap();
                    let faults = body["faults"].as_array().unwrap().clone();
                    for fault in &faults {
                        assert_eq!(check(fault), Ok(()), "{fault}");
                    }
                    faults
                })
                .collect()
        }

        /// `(site, kind, count)` of every document it took, in order; sorted within a request.
        pub fn faults(&self) -> Vec<(String, String, u64)> {
            self.requests()
                .iter()
                .flat_map(|request| {
                    let mut faults: Vec<_> = request
                        .iter()
                        .map(|f| {
                            (
                                f["site"].as_str().unwrap().to_string(),
                                f["kind"].as_str().unwrap().to_string(),
                                f["count"].as_u64().unwrap(),
                            )
                        })
                        .collect();
                    faults.sort();
                    faults
                })
                .collect()
        }

        /// Wait until it has taken `n` requests.
        pub async fn until(&self, n: usize) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.taken.lock().unwrap().len() < n {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{n} requests within 10s, not {:?}", self.faults()));
        }
    }

    /// Faults sent to `receiver`, with the protocol's own window and the given folder.
    pub fn faults_to(receiver: &Receiver, folder: &std::path::Path) -> Faults {
        Faults::start(Settings::new(receiver.url.clone(), folder.join("faults")))
    }

    /// This process's panics reported to `faults` until it is dropped. The hook is the process's,
    /// so the tests that use one run one at a time.
    pub struct PanicsReported(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

    pub async fn report_panics_to(faults: &Faults) -> PanicsReported {
        static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let guard = ONE_AT_A_TIME.lock().await;
        faults.report_panics();
        PanicsReported(guard)
    }

    impl Drop for PanicsReported {
        fn drop(&mut self) {
            // A test that failed is panicking now, and may not touch the hook.
            if !std::thread::panicking() {
                let _ = std::panic::take_hook();
            }
        }
    }

    /// `(site, kind)` of one fault taken once, for comparing with [`Receiver::faults`].
    pub fn once(site: &str, kind: &str) -> (String, String, u64) {
        (site.to_string(), kind.to_string(), 1)
    }

    /// The protocol's answer to a request's body: a status, and a result for each document.
    pub fn answer(body: &str) -> (u16, Value) {
        let refused = |why: &str| (400, json!({ "error": why }));
        if body.len() > 262_144 {
            return (413, json!({"error": "too long"}));
        }
        let Ok(body) = serde_json::from_str::<Value>(body) else {
            return refused("not JSON");
        };
        let Some(faults) = body.get("faults").and_then(Value::as_array) else {
            return refused("no faults");
        };
        if !(1..=50).contains(&faults.len()) {
            return refused("1 to 50 faults");
        }
        let results: Vec<String> = faults
            .iter()
            .map(|fault| match check(fault) {
                Ok(()) => "filed".to_string(),
                Err(field) => format!("invalid: {field}: the protocol does not take it"),
            })
            .collect();
        (202, json!({ "results": results }))
    }

    /// The protocol's rules for one document (version 1): the field it breaks, if any.
    pub fn check(envelope: &Value) -> Result<(), &'static str> {
        let made_of =
            |text: &str, allowed: fn(char) -> bool| !text.is_empty() && text.chars().all(allowed);
        let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        let site = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
        let kind = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        if !envelope.is_object() {
            return Err("envelope");
        }
        let field = |name: &str| envelope.get(name).filter(|v| !v.is_null());
        let text = |name: &'static str| field(name).and_then(Value::as_str).ok_or(name);

        if field("v").and_then(Value::as_u64) != Some(1) {
            return Err("v");
        }
        let id = text("id")?;
        let groups: Vec<usize> = id.split('-').map(str::len).collect();
        if groups != [8, 4, 4, 4, 12] || !id.chars().all(|c| c == '-' || c.is_ascii_hexdigit()) {
            return Err("id");
        }
        if !made_of(text("app")?, word) {
            return Err("app");
        }
        if field("repo").is_some() && !made_of(text("repo")?, word) {
            return Err("repo");
        }
        if !made_of(text("site")?, site) {
            return Err("site");
        }
        if !made_of(text("kind")?, kind) {
            return Err("kind");
        }
        let count = field("count")
            .filter(|v| v.is_u64())
            .and_then(Value::as_u64);
        if !count.is_some_and(|n| (1..=1_000_000).contains(&n)) {
            return Err("count");
        }
        for name in ["first", "last"] {
            let time = text(name)?;
            let shaped = time.len() >= 20 && time.as_bytes()[10] == b'T' && time.ends_with('Z');
            if !shaped || chrono::DateTime::parse_from_rfc3339(time).is_err() {
                return Err(name);
            }
        }
        for name in ["build", "platform"] {
            if text(name)?.is_empty() {
                return Err(name);
            }
        }
        for name in ["shown", "detail", "where"] {
            if field(name).is_some() {
                text(name)?;
            }
        }
        if let Some(steps) = field("steps")
            && !steps
                .as_array()
                .is_some_and(|s| s.iter().all(Value::is_string))
        {
            return Err("steps");
        }
        if let Some(context) = field("context")
            && !context
                .as_object()
                .is_some_and(|c| c.values().all(Value::is_string))
        {
            return Err("context");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use serde_json::Value;
    use tempfile::TempDir;

    use super::stand_in::{Mood, Receiver, check, faults_to, once};
    use super::*;

    /// One of every fault there is, both ways of the ones that have two. The match makes a new
    /// one a line here.
    fn every_fault() -> Vec<Fault> {
        let refused = Cause::TdLib(400);
        let full = Cause::Io(ErrorKind::PermissionDenied, Some(13));
        let mut all = vec![
            Fault::PollDropped,
            Fault::PollUnverified,
            Fault::PollLeftOpen(refused),
            Fault::SocketUnprepared(Cause::Tg("Other")),
            Fault::SocketUnbound(full),
            Fault::SocketNotAccepted(full),
            Fault::TdlibNotStarted(Cause::Tg("AuthFailed")),
            Fault::TdlibNotSynced,
            Fault::FilesNotLimited(refused),
            Fault::TdlibClosed { logged_out: true },
            Fault::TdlibClosed { logged_out: false },
            Fault::ClientNotReclaimed,
        ];
        let place = Place {
            module: "commands::serve".to_string(),
            line: 214,
        };
        for task in [Task::ReactionPoll, Task::Connection, Task::Other] {
            all.push(Fault::Panicked(task, Some(place.clone())));
        }
        for fault in &all {
            match fault {
                Fault::PollDropped
                | Fault::PollUnverified
                | Fault::PollLeftOpen(_)
                | Fault::SocketUnprepared(_)
                | Fault::SocketUnbound(_)
                | Fault::SocketNotAccepted(_)
                | Fault::TdlibNotStarted(_)
                | Fault::TdlibNotSynced
                | Fault::FilesNotLimited(_)
                | Fault::TdlibClosed { .. }
                | Fault::ClientNotReclaimed
                | Fault::Panicked(Task::ReactionPoll | Task::Connection | Task::Other, _) => {}
            }
        }
        all
    }

    fn kept_in(folder: &Path) -> Vec<String> {
        let Ok(files) = std::fs::read_dir(folder.join("faults")) else {
            return vec![];
        };
        let mut names: Vec<String> = files
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    const LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn a_site_is_a_literal_that_names_one_place() {
        // One name for each: the poll's stop and TDLib's close are one place with two kinds.
        let mut names = HashSet::new();
        for fault in every_fault() {
            let site = fault.site();
            assert!(site.len() <= 64 && site.contains('.'), "{site}");
            assert!(
                site.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c)),
                "{site}"
            );
            assert!(names.insert((site, fault.kind())), "{site} twice");
        }
        assert_eq!(names.len(), every_fault().len());

        // Each fault is made at one place in tg's code. Sites are literals in this file alone:
        // `Fault::site` returns a `&'static str` and nothing takes a site from elsewhere.
        let source = |file: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(file);
            let text = std::fs::read_to_string(path).unwrap();
            text.split("#[cfg(test)]").next().unwrap().to_string()
        };
        let mut code = String::new();
        for entry in ["", "commands"] {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join(entry);
            for file in std::fs::read_dir(dir).unwrap() {
                let name = file.unwrap().file_name().into_string().unwrap();
                if name.ends_with(".rs") && name != "faults.rs" {
                    code += &source(&Path::new(entry).join(name).to_string_lossy());
                }
            }
        }
        let made = |what: &str| {
            code.match_indices(what)
                .filter(|(at, _)| {
                    let next = code[at + what.len()..].chars().next();
                    !next.is_some_and(char::is_alphanumeric)
                })
                .count()
        };
        for what in [
            "Fault::PollDropped",
            "Fault::PollUnverified",
            "Fault::PollLeftOpen",
            "Fault::SocketUnprepared",
            "Fault::SocketUnbound",
            "Fault::SocketNotAccepted",
            "Fault::TdlibNotStarted",
            "Fault::TdlibNotSynced",
            "Fault::FilesNotLimited",
            "Fault::TdlibClosed",
            "Fault::ClientNotReclaimed",
            "Task::ReactionPoll",
            "Task::Connection",
        ] {
            assert_eq!(made(what), 1, "{what}");
        }
        assert_eq!(made("Faults::from_env"), 1, "tg serve alone starts it");
    }

    #[tokio::test]
    async fn every_fault_is_a_document_the_protocol_takes() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());
        for fault in every_fault() {
            faults.report(fault);
        }
        faults.finish(LIMIT).await;

        let sent: Vec<Value> = receiver.requests().into_iter().flatten().collect();
        assert_eq!(sent.len(), every_fault().len());
        let ids: HashSet<&str> = sent.iter().map(|f| f["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), sent.len());
        for fault in &sent {
            assert_eq!(fault["app"], "tg");
            assert_eq!(fault["repo"], "tg");
            assert_eq!(fault["count"], 1);
            assert_eq!(fault["build"], env!("CARGO_PKG_VERSION"));
            assert!(fault["kind"].as_str().unwrap().len() <= 80);
            assert!(fault["detail"].as_str().unwrap().len() <= 2000);
        }
        assert!(kept_in(dir.path()).is_empty(), "what is taken is let go");
    }

    /// The stand-in's rules are the protocol's: they agree with its published cases, read where
    /// they are checked out. Every document the tests see sent is held to these rules.
    #[test]
    fn the_rules_here_are_the_protocols_own() {
        let Some(home) = std::env::var_os("MEDIC_HOME") else {
            eprintln!("MEDIC_HOME is not set: the fault protocol's own cases are not checked");
            return;
        };
        let cases = |file: &str| -> Vec<Value> {
            let path = Path::new(&home).join("fixtures/v1").join(file);
            let text = std::fs::read(&path).unwrap_or_else(|e| panic!("{file}: {e}"));
            serde_json::from_slice(&text).unwrap()
        };
        let envelopes = cases("envelopes.json");
        assert!(envelopes.len() > 50);
        for case in envelopes {
            let expected = match case["expect"]["result"].as_str().unwrap() {
                "filed" => Ok(()),
                _ => Err(case["expect"]["field"].as_str().unwrap()),
            };
            assert_eq!(check(&case["envelope"]), expected, "{}", case["name"]);
        }
        // And a request is answered as it says: the status, and each result's beginning.
        let mut answered = 0;
        for case in cases("requests.json") {
            if case.get("body").is_none() || case.get("headers").is_some_and(|h| !h.is_null()) {
                continue;
            }
            let (status, answer) = stand_in::answer(&case["body"].to_string());
            if case.get("pad_to").is_none_or(Value::is_null) {
                assert_eq!(case["expect"]["status"], status, "{}", case["name"]);
            }
            if let (202, Some(expected)) = (status, case["expect"]["results"].as_array()) {
                let answer: Answer = serde_json::from_value(answer).unwrap();
                assert_eq!(answer.results.len(), expected.len(), "{}", case["name"]);
                for (result, expected) in answer.results.iter().zip(expected) {
                    assert!(result.starts_with(expected.as_str().unwrap()), "{result}");
                }
                answered += 1;
            }
        }
        assert!(answered >= 3, "{answered}");
    }

    #[tokio::test]
    async fn a_repeat_within_the_window_adds_to_a_count_that_goes_with_the_next_report() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());
        faults.report(Fault::PollDropped);
        receiver.until(1).await;
        faults.finish(LIMIT).await;
        for _ in 0..3 {
            faults.report(Fault::PollDropped);
        }
        faults.finish(LIMIT).await;
        assert_eq!(receiver.asked(), 1, "a repeat sends nothing by itself");
        assert_eq!(kept_in(dir.path()), ["reaction-poll.stop--Dropped.json"]);

        faults.report(Fault::TdlibNotSynced);
        faults.finish(LIMIT).await;
        assert_eq!(
            receiver.faults(),
            [
                once("reaction-poll.stop", "Dropped"),
                ("reaction-poll.stop".into(), "Dropped".into(), 3),
                once("tdlib.sync", "TimedOut"),
            ]
        );
        assert!(kept_in(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn a_repeat_after_the_window_is_sent_at_once() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = Faults::start(Settings {
            window: Duration::ZERO,
            ..Settings::new(receiver.url.clone(), dir.path().join("faults"))
        });
        for _ in 0..2 {
            faults.report(Fault::PollDropped);
            faults.finish(LIMIT).await;
        }
        assert_eq!(
            receiver.faults(),
            [
                once("reaction-poll.stop", "Dropped"),
                once("reaction-poll.stop", "Dropped"),
            ]
        );
    }

    #[tokio::test]
    async fn what_happens_again_while_it_is_sent_is_not_lost() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Full).await;
        let faults = faults_to(&receiver, dir.path());
        faults.report(Fault::PollDropped);
        faults.finish(LIMIT).await;
        faults.report(Fault::PollDropped);
        let reporter = faults.0.as_ref().unwrap();
        // As the receiver answers the one it was sent, two more have been counted.
        let sent = reporter.known()["reaction-poll.stop--Dropped"]
            .waiting
            .clone()
            .unwrap();
        faults.report(Fault::PollDropped);
        faults.report(Fault::PollDropped);
        reporter.settle(std::slice::from_ref(&sent), &["filed".to_string()]);

        let left = reporter.known()["reaction-poll.stop--Dropped"]
            .waiting
            .clone()
            .unwrap();
        assert_eq!((sent.count, left.count), (2, 2));
        assert_ne!(left.id, sent.id);
        assert_eq!(kept_in(dir.path()), ["reaction-poll.stop--Dropped.json"]);
    }

    #[tokio::test]
    async fn what_is_not_taken_goes_with_the_next_report() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Full).await;
        let faults = faults_to(&receiver, dir.path());
        faults.report(Fault::PollDropped);
        faults.finish(LIMIT).await;
        assert_eq!(receiver.asked(), 1);
        assert_eq!(kept_in(dir.path()), ["reaction-poll.stop--Dropped.json"]);

        receiver.turn(Mood::Answers);
        faults.report(Fault::ClientNotReclaimed);
        faults.finish(LIMIT).await;
        assert_eq!(
            receiver.faults(),
            [
                once("reaction-poll.stop", "Dropped"),
                once("tdlib.reclaim", "StillHeld"),
            ]
        );
        assert!(kept_in(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn what_is_kept_is_bounded_and_goes_with_the_next_start() {
        let dir = TempDir::new().unwrap();
        let gone = Receiver::start(Mood::Down).await;
        let down = Faults::start(Settings {
            keep: 3,
            ..Settings::new(gone.url, dir.path().join("faults"))
        });
        for fault in every_fault() {
            down.report(fault);
        }
        // One that waits already is still counted.
        down.report(Fault::PollDropped);
        down.finish(LIMIT).await;
        assert_eq!(
            kept_in(dir.path()),
            [
                "reaction-poll.close--TdLib.400.json",
                "reaction-poll.stop--Dropped.json",
                "reaction-poll.stop--Unverified.json",
            ]
        );
        std::fs::write(dir.path().join("faults/broken.json"), "{").unwrap();

        let receiver = Receiver::start(Mood::Answers).await;
        let started = faults_to(&receiver, dir.path());
        started.finish(LIMIT).await;
        assert_eq!(
            receiver.faults(),
            [
                once("reaction-poll.close", "TdLib.400"),
                ("reaction-poll.stop".into(), "Dropped".into(), 2),
                once("reaction-poll.stop", "Unverified"),
            ]
        );
        assert!(kept_in(dir.path()).is_empty(), "the broken one is gone too");
    }

    #[tokio::test]
    async fn a_receiver_that_never_answers_holds_nobody_up() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Silent).await;
        let faults = faults_to(&receiver, dir.path());
        let started = Instant::now();
        faults.report(Fault::PollDropped);
        faults.report(Fault::PollUnverified);
        assert!(started.elapsed() < Duration::from_millis(500));
        faults.finish(Duration::from_millis(200)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(kept_in(dir.path()).len(), 2);
    }

    #[tokio::test]
    async fn without_an_address_there_is_nothing() {
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("faults");
        for value in [None, Some(""), Some("nowhere"), Some("file:///tmp/x")] {
            let faults = Faults::from_env(value.map(OsStr::new), folder.clone());
            assert!(!faults.is_on(), "{value:?}");
            faults.report(Fault::PollDropped);
            faults.finish(LIMIT).await;
            assert!(!folder.exists());
        }
        let on = Faults::from_env(Some(OsStr::new("http://127.0.0.1:9/v1/faults")), folder);
        assert!(on.is_on());
    }

    #[test]
    fn a_cause_is_its_type_and_number_never_its_text() {
        let io = std::io::Error::from_raw_os_error(13);
        assert_eq!(Cause::from(&io).kind(), "Io.PermissionDenied");
        assert_eq!(Cause::from(&TgError::Io(io)).errno(), Some(13));
        let refused = TgError::from(tdlib_rs::types::Error {
            code: 401,
            message: "Unauthorized".to_string(),
        });
        assert_eq!(refused.to_string(), "TDLib error: Unauthorized");
        assert_eq!(Cause::from(&refused).kind(), "TdLib.401");
        let named = TgError::ChatNotFound("Olga Marsh".to_string());
        assert_eq!(Cause::from(&named).kind(), "ChatNotFound");
    }
}
