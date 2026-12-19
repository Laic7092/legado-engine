use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("internal error: {0:#}")]
    Internal(#[from] anyhow::Error),
}

/// Machine-readable reason for a failed call.
///
/// Hosts used to get only a string and had to pattern-match prose to tell "the
/// network died" from "the rule matched nothing" from "the user cancelled".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// The caller cancelled through `legado_cancel`.
    Cancelled,
    /// A request or script hit its deadline.
    Timeout,
    /// The request never produced a response (DNS, TLS, connection reset).
    Network,
    /// The server answered, with a status the engine treats as a failure.
    HttpStatus,
    /// The source's rule found nothing (no chapters, no text, no articles).
    Rule,
    /// The source needs a login the engine does not have.
    Login,
    /// The call was given incomplete input (no `searchUrl`, no `bookUrl`, …).
    Config,
    /// The source wants the host's browser (webView/login/challenge).
    Browser,
    /// The source wants a capability the engine does not implement.
    Unsupported,
    /// The script or the engine itself failed.
    Internal,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Cancelled => "cancelled",
            Code::Timeout => "timeout",
            Code::Network => "network",
            Code::HttpStatus => "http_status",
            Code::Rule => "rule",
            Code::Login => "login",
            Code::Config => "config",
            Code::Browser => "browser_required",
            Code::Unsupported => "unsupported",
            Code::Internal => "internal",
        }
    }
}

/// Best-effort classification of an engine error.
pub fn classify(error: &anyhow::Error) -> Code {
    if crate::cancel::is_cancelled(error) {
        return Code::Cancelled;
    }
    // `AppError::Internal` wraps an `anyhow::Error` without exposing it as a
    // source, so an inner cancellation or timeout would read as "internal".
    match error.downcast_ref::<AppError>() {
        Some(AppError::Internal(inner)) => return classify(inner),
        Some(AppError::BadRequest(_)) => return Code::Config,
        None => {}
    }
    if error
        .downcast_ref::<crate::service::source_browser::BrowserRequired>()
        .is_some()
    {
        return Code::Browser;
    }
    if let Some(reqwest) = error.downcast_ref::<reqwest::Error>() {
        return if reqwest.is_timeout() {
            Code::Timeout
        } else {
            Code::Network
        };
    }
    if error.downcast_ref::<std::io::Error>().is_some() {
        return Code::Network;
    }
    let message = format!("{error:#}").to_ascii_lowercase();
    if message.contains("timed out") || message.contains("timeout") {
        Code::Timeout
    } else if message.contains("the source answered ") || message.contains("http ") {
        Code::HttpStatus
    } else if message.contains("found no ") || message.contains("rule ") {
        Code::Rule
    } else if message.contains("browser_required") {
        Code::Browser
    } else if message.contains("login") || message.contains("登录") || message.contains("登陆")
    {
        Code::Login
    } else if message.contains(" not implemented")
        || message.contains("unsupported")
        || message.contains("not supported")
        || message.contains("webview")
    {
        Code::Unsupported
    } else if message.contains("has no ")
        || message.contains("no searchurl")
        || message.contains("is empty")
        || message.contains("must be ")
    {
        Code::Config
    } else {
        Code::Internal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_call_is_its_own_code() {
        let error = crate::cancel::error().context("request the source");
        assert_eq!(classify(&error), Code::Cancelled);
    }

    #[test]
    fn rules_that_found_nothing_are_not_network_errors() {
        let error = anyhow::anyhow!("the toc rule found no chapters");
        assert_eq!(classify(&error), Code::Rule);
    }

    #[test]
    fn an_http_status_is_reported_as_such() {
        let error = anyhow::anyhow!("the source answered 404 for https://example.test/x");
        assert_eq!(classify(&error), Code::HttpStatus);
    }

    #[test]
    fn missing_input_is_a_config_problem() {
        assert_eq!(
            classify(&anyhow::anyhow!("this source has no searchUrl")),
            Code::Config
        );
        let empty = anyhow::anyhow!("the chapter has no url");
        assert_eq!(classify(&empty), Code::Config);
    }

    #[test]
    fn a_webview_request_is_reported_as_unsupported() {
        let error = anyhow::anyhow!("this URL needs the platform's browser (webView): x");
        assert_eq!(classify(&error), Code::Unsupported);
    }

    #[test]
    fn a_browser_request_has_its_own_code() {
        let error = crate::service::source_browser::browser_required("challenge");
        assert_eq!(classify(&error), Code::Browser);
    }
}
