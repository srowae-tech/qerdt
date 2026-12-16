//! 业务命令：全部委托给当前激活的视频源插件（QuickJS 沙箱）；未导入源时返回明确错误。

pub(crate) mod account;
pub(crate) mod aggregate;
pub(crate) mod feed;
pub(crate) mod interact;
pub(crate) mod lines;
pub(crate) mod platform;
pub(crate) mod update;
pub(crate) mod video;

#[allow(unused_imports)]
pub use account::*;
#[allow(unused_imports)]
pub use feed::*;
#[allow(unused_imports)]
pub use interact::*;
#[allow(unused_imports)]
pub use lines::*;
#[allow(unused_imports)]
pub use platform::*;
#[allow(unused_imports)]
pub use update::*;
#[allow(unused_imports)]
pub use video::*;

use crate::net::base;
use crate::session::{Session, SessionStore};
use serde_json::Value;
use std::sync::Arc;

pub struct Api {
    pub session: Arc<SessionStore>,
}

impl Api {
    pub fn with_session(session: Arc<SessionStore>) -> Self {
        Self { session }
    }

    pub(crate) fn optional_token(&self) -> Option<String> {
        let (source_id, origin) = (crate::source::active_source_id(), base());
        if source_id.is_empty() || origin.is_empty() {
            return None;
        }
        self.session.token(&source_id, &origin).filter(|_| {
            !crate::network_policy::strict_security() || crate::net::trusted_auth_origin(&origin)
        })
    }

    pub(crate) async fn source_call(&self, method: &str, input: Value) -> Result<Value, String> {
        crate::source::invoke_active(method, input, self.optional_token(), None).await
    }

    pub(crate) fn account_session(
        &self,
        expected_user_id: Option<i64>,
        expected_origin: Option<&str>,
        expected_source_id: Option<&str>,
    ) -> Result<Session, String> {
        let (source_id, origin) = (crate::source::active_source_id(), base());
        if source_id.is_empty() {
            return Err("shared.pleaseSignInFirst".into());
        }
        if expected_source_id.is_some_and(|value| !value.is_empty() && value != source_id) {
            return Err("error.accountOrLineChanged".into());
        }
        let session = self
            .session
            .snapshot(&source_id, &origin)
            .ok_or_else(|| "shared.pleaseSignInFirst".to_string())?;
        if expected_origin.is_some_and(|value| value != origin)
            || expected_user_id
                .is_some_and(|value| session.user.get("id").and_then(Value::as_i64) != Some(value))
        {
            return Err("error.accountOrLineChanged".into());
        }
        Ok(session)
    }

    pub(crate) async fn account_source_call(
        &self, method: &str, input: Value, expected_user_id: Option<i64>, expected_origin: Option<&str>,
    ) -> Result<Value, String> {
        self.account_source_call_scoped(method, input, expected_user_id, expected_origin, None).await
    }

    pub(crate) async fn account_source_call_scoped(
        &self, method: &str, input: Value,
        expected_user_id: Option<i64>, expected_origin: Option<&str>, expected_source_id: Option<&str>,
    ) -> Result<Value, String> {
        let session = self.account_session(expected_user_id, expected_origin, expected_source_id)?;
        let result = crate::source::invoke_active(
            method, input, Some(session.token.clone()), Some(session.origin.clone()),
        ).await?;
        if crate::source::active_source_id() != session.source_id
            || base() != session.origin
            || !self.session.is_current(&session)
        {
            return Err("error.accountOrLineChanged".into());
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn frontend_cannot_bypass_url_policy_with_opener_commands() {
        let capability: Value =
            serde_json::from_str(include_str!("../../capabilities/default.json")).unwrap();
        for permission in capability["permissions"].as_array().unwrap() {
            let name = permission
                .as_str()
                .or_else(|| permission["identifier"].as_str())
                .unwrap();
            assert!(
                !name.starts_with("opener:"),
                "frontend opener command exposed: {name}"
            );
        }
    }

    #[test]
    fn external_links_are_urls_not_shell_commands() {
        for raw in [
            "https://example.com/|calc.exe",
            "https://example.com/?a=1&b=2",
            "https://example.com/%25PATH%25",
            "https://example.com/%VAR%",
        ] {
            assert!(crate::network_policy::parse_target(raw).is_ok());
        }
        for raw in [
            "file:///etc/passwd",
            "mailto:user@example.com",
            "tel:123",
            "data:text/html,test",
            "javascript:alert(1)",
            "https://example.com/\0cmd",
            "https://user:password@example.com/",
        ] {
            assert!(crate::network_policy::parse_target(raw).is_err());
        }
    }
}
