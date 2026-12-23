//! How much of what TDLib downloads `tg serve` lets it keep ([`ENV`]).
//!
//! TDLib keeps a copy of every file it downloads under `files/` in the data directory and by itself
//! removes none, so a server that downloads for others grows without end. Its own storage
//! optimizer is the bound: once a day (the first time 1 to 17 minutes after it is turned on) it
//! removes the files used longest ago until the rest fit. A file removed is downloaded again when
//! it is next asked for. Read from TDLib's source at `11e254af` (1.8.61:
//! `td/telegram/StorageManager.cpp`, `td/telegram/files/FileGcParameters.cpp`, `FileGcWorker.cpp`).

use std::ffi::OsStr;

use tdlib_rs::enums::OptionValue;
use tdlib_rs::types::{OptionValueBoolean, OptionValueInteger};

use crate::error::{Result, TgError};

/// The most TDLib keeps of what it downloads, in MiB. Unset or empty: no limit.
pub const ENV: &str = "TG_FILES_MAX_MIB";

/// Read [`ENV`]'s value; `None`: no limit. Anything but a whole number above zero is refused, so a
/// typo cannot quietly leave the files growing.
pub fn setting(value: Option<&OsStr>) -> Result<Option<u32>> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|v| v.parse().ok())
        .filter(|mib| *mib > 0)
        .map(Some)
        .ok_or_else(|| {
            TgError::Other(format!(
                "{ENV} must be a whole number of MiB above zero; refusing to start tg serve"
            ))
        })
}

/// What TDLib is told, in order. It keeps its options in its database, so no limit is said too:
/// left out, one set earlier would stay on.
pub fn options(max_mib: Option<u32>) -> Vec<(&'static str, OptionValue)> {
    let on = OptionValue::Boolean(OptionValueBoolean {
        value: max_mib.is_some(),
    });
    let integer = |value| OptionValue::Integer(OptionValueInteger { value });
    let mut options = vec![];
    if let Some(mib) = max_mib {
        // In KiB, whatever td_api.tl says of bytes elsewhere: TDLib shifts it left by 10.
        options.push(("storage_max_files_size", integer(i64::from(mib) * 1024)));
        // The size alone decides: TDLib's default removes whatever was not used for 23 hours.
        options.push((
            "storage_max_time_from_last_access",
            integer(i64::from(i32::MAX)),
        ));
    }
    options.push(("use_storage_optimizer", on));
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_a_whole_number_of_mib_above_zero() {
        let read = |value: &str| setting(Some(OsStr::new(value)));
        assert_eq!(setting(None).unwrap(), None);
        assert_eq!(read("").unwrap(), None);
        assert_eq!(read("1024").unwrap(), Some(1024));
        for value in ["0", "-1", "1.5", "1GB", "off", " 1024"] {
            let refused = read(value).unwrap_err().to_string();
            assert!(refused.contains(ENV), "{value:?}: {refused}");
        }
    }

    #[test]
    fn a_limit_turns_the_optimizer_on_last_with_the_size_in_kib_alone_deciding() {
        let integer = |value| OptionValue::Integer(OptionValueInteger { value });
        let on = |value| OptionValue::Boolean(OptionValueBoolean { value });
        assert_eq!(
            options(Some(1024)),
            [
                ("storage_max_files_size", integer(1_048_576)),
                ("storage_max_time_from_last_access", integer(2_147_483_647)),
                ("use_storage_optimizer", on(true)),
            ]
        );
        assert_eq!(options(None), [("use_storage_optimizer", on(false))]);
    }
}
