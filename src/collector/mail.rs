use std::borrow::Cow;

use serde_json::{Value, json};

use crate::collector::{Badge, BadgeTone, CollectContext, Collector, RegisterContext};
use crate::store::MailKind;

/// Built-in collector for outbound email and SMS messages captured during a request.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct MailCollector;

impl MailCollector {
    /// Tab identifier (`"mail"`).
    pub const ID: &'static str = "mail";

    /// Creates a new [`MailCollector`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Collector for MailCollector {
    fn id(&self) -> Cow<'static, str> {
        Cow::Borrowed(Self::ID)
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Mail")
    }

    fn register(&self, cx: &mut RegisterContext<'_>) {
        cx.enable_telemetry_capture();
    }

    fn badge(&self, cx: &CollectContext<'_>) -> Option<Badge> {
        let count = cx.snapshot().mails.len();
        (count > 0).then(|| Badge::new(count).with_tone(BadgeTone::Info))
    }

    fn collect(&self, cx: &CollectContext<'_>) -> Value {
        let snapshot = cx.snapshot();
        let mail_count = snapshot
            .mails
            .iter()
            .filter(|m| m.kind == MailKind::Mail)
            .count();
        let sms_count = snapshot
            .mails
            .iter()
            .filter(|m| m.kind == MailKind::Sms)
            .count();

        json!({
            "count": snapshot.mails.len(),
            "mail_count": mail_count,
            "sms_count": sms_count,
            "truncated_count": snapshot.truncated_mails,
            "items": snapshot.mails,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::collector::RequestSnapshot;
    use crate::store::CapturedMail;

    #[test]
    fn summarizes_outbound_mail_and_sms_counts() {
        let collector = MailCollector::new();
        let empty = RequestSnapshot::default();
        assert_eq!(collector.badge(&CollectContext::new(&empty)), None);

        let mut snapshot = RequestSnapshot::default();
        snapshot.mails.push(
            CapturedMail::new(MailKind::Mail, Duration::from_millis(3))
                .with_from("noreply@example.com")
                .with_to("user@example.com")
                .with_subject("Welcome"),
        );
        snapshot.mails.push(
            CapturedMail::new(MailKind::Sms, Duration::from_millis(6))
                .with_to("+15550001234")
                .with_text_preview("Code: 123456"),
        );
        snapshot.truncated_mails = 1;

        let cx = CollectContext::new(&snapshot);
        assert_eq!(
            collector.badge(&cx),
            Some(Badge::new(2).with_tone(BadgeTone::Info))
        );

        let data = collector.collect(&cx);
        assert_eq!(data["count"], 2);
        assert_eq!(data["mail_count"], 1);
        assert_eq!(data["sms_count"], 1);
        assert_eq!(data["truncated_count"], 1);
        assert_eq!(data["items"][0]["subject"], "Welcome");
        assert_eq!(data["items"][1]["kind"], "sms");
    }
}
