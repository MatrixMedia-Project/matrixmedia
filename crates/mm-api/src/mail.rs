//! Mail that this server sends, through the mail server in `email.smtp_url`.

use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use mm_core::config::EmailConfig;

const WITHIN: Duration = Duration::from_secs(20);

/// Can mail be sent at all?
pub fn is_set_up(config: &EmailConfig) -> bool {
    !config.smtp_url.is_empty() && !config.from.is_empty()
}

/// Hands a plain text mail to the mail server. `Ok` means that it took the mail, not that it has
/// arrived. The error never holds the address of the mail server, which has its password in it.
pub async fn send(config: &EmailConfig, to: &str, subject: &str, text: &str) -> Result<(), String> {
    let address = |of: &str, s: &str| s.parse().map_err(|_| format!("{of} is not an email address"));
    // A mail without a number of its own, or with one of "localhost", looks like spam.
    let domain = config.from.rsplit('@').next().unwrap_or_default();
    let mail = Message::builder()
        .message_id(Some(format!("<{}@{domain}>", uuid::Uuid::new_v4())))
        .from(address("email.from", &config.from)?)
        .to(address("the receiver", to)?)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(text.to_owned())
        .map_err(|e| format!("the mail could not be written: {e}"))?;
    let server = AsyncSmtpTransport::<Tokio1Executor>::from_url(&config.smtp_url)
        .map_err(|_| "email.smtp_url is not the address of a mail server".to_owned())?
        .timeout(Some(WITHIN))
        .build();
    server.send(mail).await.map(|_| ()).map_err(|e| format!("the mail server did not take it: {e}"))
}
