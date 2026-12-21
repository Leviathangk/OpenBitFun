//! Linux uses the current user's logind session and local Linux-PAM policy.
//! Do not install or contact the former root socket helper. Legacy clients
//! reaching this API receive a clear refusal instead of a false success.

const RETIRED: &str =
    "unlock_unsupported_platform: Linux unlock uses the active user session, not a root service";

pub fn is_running() -> bool {
    false
}

pub async fn ensure_installed(_username: &str) -> Result<(), String> {
    Err(RETIRED.into())
}

pub async fn unlock(_username: &str, _password: &str) -> Result<(), String> {
    Err(RETIRED.into())
}

pub fn run_cli(_args: &[String]) -> Result<(), String> {
    Err(RETIRED.into())
}
