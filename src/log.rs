//! Log lines prefixed with a New York timestamp.

/// Print a timestamped line to stdout.
macro_rules! log_info {
    ($($arg:tt)*) => {
        println!("[{}] {}", $crate::watch::schedule::eastern_timestamp(), format_args!($($arg)*))
    };
}

/// Print a timestamped line to stderr.
macro_rules! log_error {
    ($($arg:tt)*) => {
        eprintln!("[{}] {}", $crate::watch::schedule::eastern_timestamp(), format_args!($($arg)*))
    };
}

pub(crate) use log_error;
pub(crate) use log_info;
