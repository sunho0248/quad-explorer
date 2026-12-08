//! Structured error types with English and Korean display formatting.

use std::fmt;

/// Display language for user-visible error messages (docs/architecture.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    #[default]
    En,
    Ko,
}

/// Core error type returned by `qx-core` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Io {
        op: &'static str,
        path: String,
        code: u32,
    },
    Cancelled,
    Config(String),
}

impl Error {
    pub fn io(op: &'static str, path: impl Into<String>, code: u32) -> Self {
        Self::Io {
            op,
            path: path.into(),
            code,
        }
    }

    /// Formats this error in the requested UI language.
    pub fn format_lang(&self, lang: Lang) -> String {
        match (self, lang) {
            (Self::Io { op, path, code }, Lang::En) => {
                format!("{op} failed for '{path}' (error {code})")
            }
            (Self::Io { op, path, code }, Lang::Ko) => {
                format!("'{path}'에서 {op} 실패 (오류 {code})")
            }
            (Self::Cancelled, Lang::En) => "Operation cancelled".to_string(),
            (Self::Cancelled, Lang::Ko) => "작업이 취소되었습니다".to_string(),
            (Self::Config(msg), Lang::En) => format!("Configuration error: {msg}"),
            (Self::Config(msg), Lang::Ko) => format!("설정 오류: {msg}"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_lang(Lang::En))
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_in_english_and_korean() {
        let err = Error::io("list", "C:\\missing", 2);
        assert!(err.format_lang(Lang::En).contains("error 2"));
        assert!(err.format_lang(Lang::Ko).contains("오류 2"));
        assert_eq!(
            Error::Cancelled.format_lang(Lang::En),
            "Operation cancelled"
        );
        assert_eq!(
            Error::Cancelled.format_lang(Lang::Ko),
            "작업이 취소되었습니다"
        );
    }
}
