use crate::client::HomeserverClient;

/// A parsed bot command.
#[derive(Debug, Clone)]
pub enum BotCommand {
    /// `!mm live [--title "..."]` -- start a live stream.
    Live { title: Option<String> },
    /// `!mm end` -- end the current stream.
    End,
    /// `!mm status` -- show stream status.
    Status,
    /// `!mm setup` -- post payment onboarding link.
    Setup,
    /// `!mm donate <amount> [message]` -- start a donation checkout.
    Donate {
        amount: u32,
        message: Option<String>,
    },
    /// `!mm tiers` -- show available subscription tiers.
    Tiers,
    /// `!mm subscribe` -- post a subscribe link.
    Subscribe,
    /// `!mm gate <tier_level>` -- set content gate (host only).
    Gate { level: u32 },
    /// `!mm ungate` -- remove content gate (host only).
    Ungate,
    /// `!mm help` -- list available commands.
    Help,
}

/// Parse a message body into a bot command, if it matches.
///
/// Returns `None` if the message is not a bot command.
pub fn parse_command(body: &str) -> Option<BotCommand> {
    let body = body.trim();
    if !body.starts_with("!mm ") && body != "!mm" {
        return None;
    }

    let parts: Vec<&str> = body.splitn(3, ' ').collect();
    match parts.get(1).copied() {
        Some("live") => {
            let title = parts.get(2).and_then(|rest| {
                let rest = rest.trim();
                if rest.starts_with("--title") {
                    rest.strip_prefix("--title")
                        .map(|t| t.trim().trim_matches('"').to_string())
                } else {
                    None
                }
            });
            Some(BotCommand::Live { title })
        }
        Some("end") => Some(BotCommand::End),
        Some("status") => Some(BotCommand::Status),
        Some("setup") => Some(BotCommand::Setup),
        Some("donate") => {
            // Parse: !mm donate <amount> [message]
            let rest = parts.get(2).map(|s| s.trim()).unwrap_or("");
            if rest.is_empty() {
                return Some(BotCommand::Help);
            }
            // Split into amount and optional message.
            let (amount_str, message) = match rest.split_once(' ') {
                Some((a, m)) => (a.trim(), Some(m.trim().to_string())),
                None => (rest, None),
            };
            // Strip leading '$' if present.
            let amount_str = amount_str.strip_prefix('$').unwrap_or(amount_str);
            match amount_str.parse::<u32>() {
                Ok(0) => Some(BotCommand::Help),
                Ok(amount) => Some(BotCommand::Donate { amount, message }),
                Err(_) => Some(BotCommand::Help),
            }
        }
        Some("tiers") => Some(BotCommand::Tiers),
        Some("subscribe") => Some(BotCommand::Subscribe),
        Some("gate") => {
            let rest = parts.get(2).map(|s| s.trim()).unwrap_or("");
            if rest.is_empty() {
                return Some(BotCommand::Help);
            }
            // Take the first token as the level.
            let level_str = rest.split_whitespace().next().unwrap_or("");
            match level_str.parse::<u32>() {
                Ok(level) if (1..=5).contains(&level) => Some(BotCommand::Gate { level }),
                _ => Some(BotCommand::Help),
            }
        }
        Some("ungate") => Some(BotCommand::Ungate),
        Some("help") | None => Some(BotCommand::Help),
        Some(_) => Some(BotCommand::Help),
    }
}

/// Replies to parsed bot commands.
///
/// MatrixMedia has no chat commands: clients use the API. Every command
/// except `help` answers that it is not available in chat, and `help` says
/// there are none. The reply is posted as `m.notice`.
#[derive(Clone)]
pub struct BotExecutor {
    _hs_client: HomeserverClient,
}

const NOT_AVAILABLE: &str =
    "This command isn't available in chat. Use the MatrixMedia app or Creator Studio.";
const HELP_NO_COMMANDS: &str =
    "MatrixMedia has no chat commands. Use the MatrixMedia app or Creator Studio.";

impl BotExecutor {
    /// Create a new bot executor.
    pub fn new(hs_client: HomeserverClient) -> Self {
        Self {
            _hs_client: hs_client,
        }
    }

    /// Execute a bot command and return the response text.
    ///
    /// The response should be sent as an `m.notice` message to the room.
    pub async fn execute(
        &self,
        _room_id: &str,
        _sender: &str,
        command: BotCommand,
    ) -> Result<String, mm_core::error::MMError> {
        let reply = match command {
            BotCommand::Help => HELP_NO_COMMANDS,
            BotCommand::Live { .. }
            | BotCommand::End
            | BotCommand::Status
            | BotCommand::Setup
            | BotCommand::Donate { .. }
            | BotCommand::Tiers
            | BotCommand::Subscribe
            | BotCommand::Gate { .. }
            | BotCommand::Ungate => NOT_AVAILABLE,
        };
        Ok(reply.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_live_command() {
        let cmd = parse_command("!mm live").unwrap();
        assert!(matches!(cmd, BotCommand::Live { title: None }));
    }

    #[test]
    fn parse_live_with_title() {
        let cmd = parse_command("!mm live --title \"My Stream\"").unwrap();
        assert!(matches!(cmd, BotCommand::Live { title: Some(t) } if t == "My Stream"));
    }

    #[test]
    fn parse_end_command() {
        let cmd = parse_command("!mm end").unwrap();
        assert!(matches!(cmd, BotCommand::End));
    }

    #[test]
    fn parse_status_command() {
        let cmd = parse_command("!mm status").unwrap();
        assert!(matches!(cmd, BotCommand::Status));
    }

    #[test]
    fn parse_help_command() {
        let cmd = parse_command("!mm help").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn not_a_command() {
        assert!(parse_command("hello world").is_none());
        assert!(parse_command("!other command").is_none());
    }

    #[test]
    fn bare_mm_is_help() {
        let cmd = parse_command("!mm").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn unknown_subcommand_is_help() {
        let cmd = parse_command("!mm foobar").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_setup_command() {
        let cmd = parse_command("!mm setup").unwrap();
        assert!(matches!(cmd, BotCommand::Setup));
    }

    #[test]
    fn parse_donate_command() {
        let cmd = parse_command("!mm donate 5").unwrap();
        assert!(matches!(
            cmd,
            BotCommand::Donate {
                amount: 5,
                message: None
            }
        ));
    }

    #[test]
    fn parse_donate_with_dollar_sign() {
        let cmd = parse_command("!mm donate $10").unwrap();
        assert!(matches!(
            cmd,
            BotCommand::Donate {
                amount: 10,
                message: None
            }
        ));
    }

    #[test]
    fn parse_donate_with_message() {
        let cmd = parse_command("!mm donate 5 Great stream!").unwrap();
        assert!(
            matches!(cmd, BotCommand::Donate { amount: 5, message: Some(m) } if m == "Great stream!")
        );
    }

    #[test]
    fn parse_donate_no_amount_is_help() {
        let cmd = parse_command("!mm donate").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_donate_invalid_amount_is_help() {
        let cmd = parse_command("!mm donate abc").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_donate_zero_is_help() {
        let cmd = parse_command("!mm donate 0").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    // ---------------------------------------------------------------
    // Subscription / gate command parsing tests
    // ---------------------------------------------------------------

    #[test]
    fn parse_tiers_command() {
        let cmd = parse_command("!mm tiers").unwrap();
        assert!(matches!(cmd, BotCommand::Tiers));
    }

    #[test]
    fn parse_subscribe_command() {
        let cmd = parse_command("!mm subscribe").unwrap();
        assert!(matches!(cmd, BotCommand::Subscribe));
    }

    #[test]
    fn parse_gate_command() {
        let cmd = parse_command("!mm gate 2").unwrap();
        assert!(matches!(cmd, BotCommand::Gate { level: 2 }));
    }

    #[test]
    fn parse_gate_command_level_5() {
        let cmd = parse_command("!mm gate 5").unwrap();
        assert!(matches!(cmd, BotCommand::Gate { level: 5 }));
    }

    #[test]
    fn parse_gate_no_level_is_help() {
        let cmd = parse_command("!mm gate").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_gate_invalid_level_is_help() {
        let cmd = parse_command("!mm gate abc").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_gate_level_zero_is_help() {
        let cmd = parse_command("!mm gate 0").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_gate_level_too_high_is_help() {
        let cmd = parse_command("!mm gate 6").unwrap();
        assert!(matches!(cmd, BotCommand::Help));
    }

    #[test]
    fn parse_ungate_command() {
        let cmd = parse_command("!mm ungate").unwrap();
        assert!(matches!(cmd, BotCommand::Ungate));
    }

    // ---------------------------------------------------------------
    // Subscription / gate executor tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn stub_commands_say_they_are_not_available() {
        let client = HomeserverClient::new(
            "http://localhost:8008".to_string(),
            "test-token".to_string(),
            "@mmbot:localhost".to_string(),
        );
        let executor = BotExecutor::new(client);
        let commands = vec![
            BotCommand::Live {
                title: Some("Test Stream".to_string()),
            },
            BotCommand::End,
            BotCommand::Status,
            BotCommand::Setup,
            BotCommand::Donate {
                amount: 10,
                message: Some("Keep it up!".to_string()),
            },
            BotCommand::Tiers,
            BotCommand::Subscribe,
            BotCommand::Gate { level: 3 },
            BotCommand::Ungate,
        ];
        for command in commands {
            let label = format!("{command:?}");
            let result = executor
                .execute("!test:localhost", "@alice:localhost", command)
                .await
                .unwrap();
            assert_eq!(result, NOT_AVAILABLE, "{label}");
        }
        let help = executor
            .execute("!test:localhost", "@alice:localhost", BotCommand::Help)
            .await
            .unwrap();
        assert_eq!(help, HELP_NO_COMMANDS);
    }

    /// Chat commands are not planned, so no reply may promise them.
    #[test]
    fn replies_promise_no_future_commands() {
        for reply in [NOT_AVAILABLE, HELP_NO_COMMANDS] {
            let lower = reply.to_lowercase();
            assert!(!lower.contains("soon"), "{reply}");
            assert!(!lower.contains(" yet"), "{reply}");
        }
    }
}
