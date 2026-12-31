//! Every error the API can return (docs/api.md §8).

use std::fmt;

macro_rules! codes {
    ($($name:ident $code:literal $status:literal $meaning:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Code { $($name),* }
        pub const CODES: &[(&str, u16, &str)] = &[$(($code, $status, $meaning)),*];
        impl Code {
            pub fn as_str(self) -> &'static str { match self { $(Code::$name => $code),* } }
            pub fn status(self) -> u16 { match self { $(Code::$name => $status),* } }
            pub fn named(s: &str) -> Code { $(if s == $code { return Code::$name; })* Code::Internal }
            pub fn meaning(self) -> &'static str { match self { $(Code::$name => $meaning),* } }
        }
    };
}

codes! {
    InvalidRequest "invalid_request" 400 "Malformed or out of range; the message names the field";
    BlockMismatch "block_mismatch" 400 "Block data does not match its hash";
    Unauthorized "unauthorized" 401 "Missing, unknown, expired or revoked credential";
    SessionExpired "session_expired" 401 "The hour since the computer proved itself is over; prove it again";
    Forbidden "forbidden" 403 "The credential is valid and lacks the scope or role";
    DeviceTokenRequired "device_token_required" 403 "This operation needs a device token, not a key secret";
    ChipRequired "chip_required" 403 "This server only accepts computers with a security chip";
    ChipWrong "chip_wrong" 403 "Signed by another security chip than the one this computer was connected with";
    CodeRequired "code_required" 403 "A code from the key owner's phone is needed first";
    CodeSetupRequired "code_setup_required" 403 "The super admin has to set up codes from a phone before the first sign-in";
    CodeWrong "code_wrong" 403 "The code from the phone is wrong or too old";
    SetupCodeWrong "setup_code_wrong" 403 "The setup code is wrong";
    NotFound "not_found" 404 "Does not exist, or the caller may not see it";
    SetupDone "setup_done" 409 "The server already has a key";
    LastAdmin "last_admin" 409 "Would leave no active admin key";
    NameTaken "name_taken" 409 "Something with that name is already there";
    NotEmpty "not_empty" 409 "The directory has contents; use recursive=true";
    CursorInvalid "cursor_invalid" 409 "Reconcile with cursor 0";
    RequestReused "request_reused" 409 "This Idempotency-Key was used for a different request";
    RequestExpired "request_expired" 409 "This Idempotency-Key is more than 7 days old";
    BatchStale "batch_stale" 409 "A later batch was already processed";
    BatchReused "batch_reused" 409 "Same batch number, different contents";
    Gone "gone" 410 "The content is past its retention period";
    TooLarge "too_large" 413 "The request or file is too large";
    UnsupportedVersion "unsupported_version" 426 "The server does not have this version of the API";
    RateLimited "rate_limited" 429 "Too many failures; see Retry-After";
    Internal "internal" 500 "Logged as server.error with this request_id";
    FolderMissing "folder_missing" 503 "The folder's disk is not there at the moment";
    SetupRequired "setup_required" 503 "Finish first-run setup";
    DiskFull "disk_full" 507 "Uploads are refused until space is freed";
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: Code,
    pub message: String,
    pub hint: Option<String>,
    /// Why access was denied, for the log only.
    pub denied: Option<(&'static str, Option<String>)>,
}

pub type Result<T> = std::result::Result<T, ApiError>;

impl ApiError {
    pub fn new(code: Code, message: impl Into<String>) -> ApiError {
        ApiError { code, message: message.into(), hint: None, denied: None }
    }
    pub fn of(code: Code) -> ApiError {
        ApiError::new(code, format!("{}.", code.meaning()))
    }
    pub fn hint(mut self, h: impl Into<String>) -> ApiError {
        self.hint = Some(h.into());
        self
    }
    pub fn invalid(message: impl Into<String>) -> ApiError {
        ApiError::new(Code::InvalidRequest, message)
    }
    pub fn not_found(what: &str) -> ApiError {
        ApiError::new(Code::NotFound, format!("There is no such {what}, or this key may not see it."))
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}
impl std::error::Error for ApiError {}

macro_rules! internal {
    ($($t:ty),*) => {$(
        impl From<$t> for ApiError {
            fn from(e: $t) -> ApiError { ApiError::new(Code::Internal, e.to_string()) }
        }
    )*};
}
internal!(rusqlite::Error, serde_json::Error, trove_engine::Error);

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> ApiError {
        match e.kind() {
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
                ApiError::of(Code::DiskFull)
            }
            _ => ApiError::new(Code::Internal, e.to_string()),
        }
    }
}
