use std::fmt;

pub type RafsResult<T> = Result<T, RafsError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RafsError {
    NotFound(String),
    AlreadyExists(String),
    NotADirectory(String),
    IsADirectory(String),
    DirectoryNotEmpty(String),
    InvalidArgument(String),
    ReadOnly(String),
    PermissionDenied(String),
    GuardrailDenied { path: String, rule_id: String },
    QuotaExceeded { branch: String, limit: u64, requested: u64 },
    NoSpace(String),
    FileTooLarge(String),
    Busy(String),
    Pinned(String),
    Conflict(String),
    Corruption(String),
    IncompatibleFormat(String),
    WalFence(String),
    Io(String),
}

impl fmt::Display for RafsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RafsError::NotFound(m) => write!(f, "not found: {m}"),
            RafsError::AlreadyExists(m) => write!(f, "already exists: {m}"),
            RafsError::NotADirectory(m) => write!(f, "not a directory: {m}"),
            RafsError::IsADirectory(m) => write!(f, "is a directory: {m}"),
            RafsError::DirectoryNotEmpty(m) => write!(f, "directory not empty: {m}"),
            RafsError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            RafsError::ReadOnly(m) => write!(f, "read-only: {m}"),
            RafsError::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            RafsError::GuardrailDenied { path, rule_id } => {
                write!(f, "guardrail '{rule_id}' denied mutation on '{path}'")
            }
            RafsError::QuotaExceeded { branch, limit, requested } => write!(
                f,
                "branch '{branch}' quota exceeded (limit={limit}, requested={requested})"
            ),
            RafsError::NoSpace(m) => write!(f, "no space left: {m}"),
            RafsError::FileTooLarge(m) => write!(f, "file too large: {m}"),
            RafsError::Busy(m) => write!(f, "resource busy: {m}"),
            RafsError::Pinned(m) => write!(f, "protected by pin: {m}"),
            RafsError::Conflict(m) => write!(f, "merge conflict: {m}"),
            RafsError::Corruption(m) => write!(f, "data corruption: {m}"),
            RafsError::IncompatibleFormat(m) => write!(f, "incompatible format: {m}"),
            RafsError::WalFence(m) => write!(f, "global WAL fence active: {m}"),
            RafsError::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for RafsError {}

impl From<std::io::Error> for RafsError {
    fn from(err: std::io::Error) -> Self {
        RafsError::Io(err.to_string())
    }
}

impl From<serde_json::Error> for RafsError {
    fn from(err: serde_json::Error) -> Self {
        RafsError::Corruption(format!("json decode/encode error: {err}"))
    }
}

pub fn error_to_errno(err: &RafsError) -> i32 {
    match err {
        RafsError::NotFound(_) => libc::ENOENT,
        RafsError::AlreadyExists(_) => libc::EEXIST,
        RafsError::NotADirectory(_) => libc::ENOTDIR,
        RafsError::IsADirectory(_) => libc::EISDIR,
        RafsError::DirectoryNotEmpty(_) => libc::ENOTEMPTY,
        RafsError::InvalidArgument(_) => libc::EINVAL,
        RafsError::ReadOnly(_) => libc::EROFS,
        RafsError::PermissionDenied(_) => libc::EACCES,
        RafsError::GuardrailDenied { .. } => libc::EROFS,
        RafsError::QuotaExceeded { .. } => libc::EDQUOT,
        RafsError::NoSpace(_) => libc::ENOSPC,
        RafsError::FileTooLarge(_) => libc::EFBIG,
        RafsError::Busy(_) | RafsError::Pinned(_) => libc::EBUSY,
        RafsError::Conflict(_) => libc::EAGAIN,
        RafsError::Corruption(_) | RafsError::WalFence(_) | RafsError::Io(_) => libc::EIO,
        RafsError::IncompatibleFormat(_) => libc::EOPNOTSUPP,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_errors_to_expected_posix_errno() {
        assert_eq!(error_to_errno(&RafsError::NotFound("x".into())), libc::ENOENT);
        assert_eq!(
            error_to_errno(&RafsError::QuotaExceeded {
                branch: "a1".into(),
                limit: 100,
                requested: 120
            }),
            libc::EDQUOT
        );
        assert_eq!(
            error_to_errno(&RafsError::GuardrailDenied {
                path: "/eval/test.py".into(),
                rule_id: "protect-eval".into()
            }),
            libc::EROFS
        );
        assert_eq!(error_to_errno(&RafsError::Corruption("crc".into())), libc::EIO);
    }
}
