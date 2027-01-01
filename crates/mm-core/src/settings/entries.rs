//! The registry table. One `setting!` line per `Config` field; the key is derived
//! from the field path, so it can never drift from the field it names.

use serde_json::Value;

use super::ValueKind::{Bool, List, OptText, OptUrl, Text, Url};
use super::{ApplyClass, Excluded, SettingDef, ValueKind, http_url};
use crate::config::{Config, LIGHTNING_SATS_PER_USD};

const LIVE: ApplyClass = ApplyClass::Live;
const RESTART: ApplyClass = ApplyClass::Restart;
const fn bootstrap(reason: &'static str) -> ApplyClass {
    ApplyClass::Bootstrap { reason }
}
/// Why most `fleet.*` settings are read-only in the dashboard for now. Being read at boot
/// is not the reason (the metering pair is too, and is editable): these start, stop, route
/// or bill for servers, so they wait for controls with a confirmation step.
const FLEET_AT_BOOT: &str = "it changes how broadcast servers are started, stopped, used or billed, so it is set in the config file or .env (read at boot) until Broadcast servers has controls with a confirmation step for it";

const fn host(service: &'static str) -> ApplyClass {
    ApplyClass::HostCoupled { service }
}
const fn int(min: i64, max: i64) -> ValueKind {
    ValueKind::Int { min, max }
}

fn leak_key(parts: &[&str]) -> &'static str {
    Box::leak(parts.join(".").into_boxed_str())
}

macro_rules! setting {
    (@check) => { None };
    (@check $check:expr) => { Some($check) };
    ($($field:ident).+ ; $group:ident, $kind:expr, $class:expr, secret: $secret:literal,
     env: $env:expr, $desc:literal $(, check: $check:expr)?) => {
        SettingDef {
            key: leak_key(&[$(stringify!($field)),+]),
            group: super::Group::$group,
            kind: $kind,
            class: $class,
            secret: $secret,
            env: $env,
            description: $desc,
            get: |c: &Config| serde_json::to_value(&c.$($field).+).expect("setting values serialize"),
            set: |c: &mut Config, v: Value| {
                // serde's message quotes the rejected value; name the rule only.
                c.$($field).+ = serde_json::from_value(v)
                    .map_err(|_| "the value does not fit this setting's type".to_string())?;
                Ok(())
            },
            check: setting!(@check $($check)?),
        }
    };
}

// Rejection messages name the rule and, in a list, the entry's position — never the
// value: they reach the boot log and the API's `problems`, and a value can be a secret or
// carry one.

fn check_cast_app_id(v: &Value) -> Result<(), String> {
    let id = v.as_str().unwrap_or_default();
    if id.is_empty() || (id.len() == 8 && id.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))) {
        return Ok(());
    }
    Err("must be the 8 characters (0-9, A-F) that Google's Cast console shows, or empty".to_string())
}

fn check_accounts(v: &Value) -> Result<(), String> {
    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
        let account = item.as_str().unwrap_or_default();
        let named = account.strip_prefix('@').and_then(|rest| rest.split_once(':'));
        if account.contains(char::is_whitespace)
            || !named.is_some_and(|(name, server)| !name.is_empty() && !server.is_empty())
        {
            return Err(format!("entry {} is not a Matrix account, such as @ana:example.org", i + 1));
        }
    }
    Ok(())
}

fn is_email(s: &str) -> bool {
    !s.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ','))
        && s.rsplit_once('@').is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
}

fn check_emails(v: &Value) -> Result<(), String> {
    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
        if !is_email(item.as_str().unwrap_or_default()) {
            return Err(format!("entry {} is not an email address", i + 1));
        }
    }
    Ok(())
}

fn check_sender(v: &Value) -> Result<(), String> {
    match v.as_str().unwrap_or_default() {
        s if s.is_empty() || is_email(s) => Ok(()),
        _ => Err("must be an email address, such as matrixmedia@example.org".into()),
    }
}

/// A password must not travel in the open.
fn check_smtp_url(v: &Value) -> Result<(), String> {
    let s = v.as_str().unwrap_or_default();
    if s.is_empty() {
        return Ok(());
    }
    let url = reqwest::Url::parse(s).map_err(|_| "is not an address such as smtps://mail.example.org")?;
    if !matches!(url.scheme(), "smtp" | "smtps") || url.host_str().is_none_or(str::is_empty) {
        return Err("must begin with smtps:// or smtp:// and name a mail server".into());
    }
    let encrypted = url.scheme() == "smtps"
        || url.query_pairs().any(|(key, value)| key == "tls" && value == "required");
    if url.password().is_some() && !encrypted {
        return Err("with a password the connection must be encrypted: use smtps://, or add ?tls=required".into());
    }
    Ok(())
}

fn check_origins(v: &Value) -> Result<(), String> {
    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
        let s = item.as_str().unwrap_or_default();
        // A bare origin (scheme://host[:port], no path) can never legitimately
        // contain '@'. Check this before parsing — and before any other error path —
        // so a malformed entry with credentials (bad port, bad host, ...) can't leak
        // the password through the generic "not an origin" message either.
        if s.contains('@') {
            return Err("origins must not contain credentials".into());
        }
        let bad = || {
            format!(
                "entry {} is not an origin — use scheme://host[:port] with no path, e.g. https://matrix.example.org",
                i + 1
            )
        };
        let u = reqwest::Url::parse(s).map_err(|_| bad())?;
        let bare = u.path() == "/" && !s.ends_with('/') && u.query().is_none() && u.fragment().is_none();
        if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() || !bare {
            return Err(bad());
        }
    }
    Ok(())
}

fn check_empty_or_url(v: &Value) -> Result<(), String> {
    match v.as_str() {
        None | Some("") => Ok(()),
        Some(s) => http_url(s, false),
    }
}

fn check_ws_url(v: &Value) -> Result<(), String> {
    let Some(s) = v.as_str() else { return Ok(()) };
    let u = reqwest::Url::parse(s).map_err(|e| format!("not a valid URL: {e}"))?;
    match u.scheme() {
        "ws" | "wss" | "http" | "https" => {}
        _ => return Err("scheme must be ws, wss, http or https".into()),
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("credentials don't belong in a URL; use the secret settings".into());
    }
    Ok(())
}

fn check_turn_uris(v: &Value) -> Result<(), String> {
    for (i, item) in v.as_array().into_iter().flatten().enumerate() {
        let s = item.as_str().unwrap_or_default();
        // A TURN/STUN URI never legitimately carries userinfo (credentials are
        // negotiated separately, via ephemeral TURN auth). Check before any other
        // rule so a rejected entry with credentials can't echo the password.
        if s.contains('@') {
            return Err("TURN/STUN entries must not contain credentials".into());
        }
        if !(s.starts_with("turn:") || s.starts_with("turns:") || s.starts_with("stun:")) {
            return Err(format!("entry {} must start with turn:, turns: or stun:", i + 1));
        }
    }
    Ok(())
}

fn check_event_namespace(v: &Value) -> Result<(), String> {
    crate::event_namespace::validate_namespace(v.as_str().unwrap_or_default())
}

fn check_redis_url(v: &Value) -> Result<(), String> {
    match v.as_str() {
        None | Some("") => Ok(()),
        Some(s) if s.starts_with("redis://") || s.starts_with("rediss://") => Ok(()),
        Some(_) => Err("must start with redis:// or rediss://".into()),
    }
}

pub(super) fn all() -> Vec<SettingDef> {
    vec![
        // ── General ───────────────────────────────────────────────────────
        setting!(server.drain_seconds; General, int(0, 600), RESTART, secret: false, env: None,
            "Seconds to let in-flight requests finish during shutdown."),
        setting!(server.widget_dir; General, OptText,
            bootstrap("a path inside the server; pointing the public /_mm/widget route at another directory would publish its files"),
            secret: false, env: Some("MM_WIDGET_DIR"),
            "Directory of built widget files served at /_mm/widget/ (empty = not served)."),
        setting!(server.feed_enabled; General, Bool, LIVE, secret: false, env: Some("MM_FEED_ENABLED"),
            "Newsfeed endpoints on or off."),
        setting!(server.search_rate_limit_per_minute; General, int(1, 6000), LIVE, secret: false, env: Some("MM_SEARCH_RATE_LIMIT_PER_MINUTE"),
            "Searches per user per minute."),
        setting!(server.request_webhook_url; General, OptUrl, LIVE, secret: true, env: Some("MM_SERVER_REQUEST_WEBHOOK_URL"),
            "Webhook notified when someone requests a server (chat webhook URLs contain a token)."),
        setting!(matrix.alert_matrix_room; General, OptText, LIVE, secret: false, env: Some("MM_ALERT_MATRIX_ROOM"),
            "Matrix room that receives operator alerts. Also new reports, while nobody is named for them."),
        setting!(reports.notify_accounts; General, List, LIVE, secret: false, env: Some("MM_REPORTS_NOTIFY_ACCOUNTS"),
            "Matrix accounts that are told about every new report, each by the bot in a private room, e.g. @ana:example.org.",
            check: check_accounts),
        setting!(reports.notify_emails; General, List, LIVE, secret: false, env: Some("MM_REPORTS_NOTIFY_EMAILS"),
            "Email addresses that are told about every new report. A mail says what kind of report it is and where to look, no names. Needs the mail server below.",
            check: check_emails),
        setting!(email.smtp_url; General, Text, LIVE, secret: true, env: Some("MM_EMAIL_SMTP_URL"),
            "Mail server for what this server sends: smtps://NAME:KEY@mail.example.org, or smtp://NAME:KEY@mail.example.org:587?tls=required. Empty: no mail is sent.",
            check: check_smtp_url),
        setting!(email.from; General, Text, LIVE, secret: false, env: Some("MM_EMAIL_FROM"),
            "Sender of these mails, e.g. matrixmedia@example.org. The mail server must allow it.",
            check: check_sender),
        // ── Matrix event names (ADR-0011) ─────────────────────────────────
        setting!(matrix.event_namespace; General, Text, RESTART, secret: false, env: None,
            "Namespace of the custom Matrix event types this server writes (default dev.matrixmedia). \
             Lower-case reverse-DNS. Every namespace ever written stays announced to clients, so a \
             change never hides events already in rooms.", check: check_event_namespace),
        setting!(matrix.event_legacy_contract; General, ValueKind::Choice { options: &["active", "retired"] },
            bootstrap("retiring the legacy event names cuts off apps already in the stores; it is a deliberate release step (ADR-0011), set in the config file"),
            secret: false, env: None,
            "active (default): keep writing the legacy event names the apps in the stores read. retired: write the current namespace only."),
        setting!(matrix.pin_event_power_levels; General, Bool, LIVE, secret: false, env: None,
            "Off (default): leave room power levels alone. On: when the room marker is checked at enable-mm, a switch change or a stream start, require power level 100 for the current-name MatrixMedia state events in that room (skipped, and tried again at the next check, where the bot lacks the power). The backfill never pins."),
        setting!(matrix.feed_sender_check; General, ValueKind::Choice { options: &["off", "log", "enforce"] }, RESTART,
            secret: false, env: None,
            "Who may send server-written feed events into the feed index. log (default): count and log a sender that is neither the bot nor at the room's state_default power, index anyway. enforce: drop it. off: no check."),
        setting!(monetization.redis_url; General, Text, RESTART, secret: true, env: Some("MM_REDIS_URL"),
            "Shared cache across instances (redis://…). Empty = in-process cache only.", check: check_redis_url),
        // ── Network ───────────────────────────────────────────────────────
        setting!(server.public_url; Network, OptUrl,
            bootstrap("the server's public identity: written into room state, the appservice registration and payment return URLs"),
            secret: false, env: Some("MM_SERVER_PUBLIC_URL"),
            "Public base URL of this server, e.g. https://matrix.example.org."),
        setting!(server.cors_origins; Network, List, LIVE, secret: false, env: Some("MM_CORS_ORIGINS"),
            "Browser origins allowed to call the API, one per line (e.g. https://matrix.example.org). \
             Empty = only the localhost development origins (http://localhost:3000, :5173 and :8080); \
             never leave it empty in production.", check: check_origins),
        setting!(server.client_bind; Network, Text, host("Traefik"), secret: false, env: None,
            "Client API listen address. Traefik routes to it."),
        setting!(server.admin_bind; Network, Text,
            bootstrap("changing it can cut the dashboard off from the admin API; set with --admin-bind"),
            secret: false, env: None, "Admin API listen address."),
        setting!(server.metrics_port; Network, int(1, 65535), host("Prometheus"), secret: false, env: Some("MM_METRICS_PORT"),
            "Prometheus metrics port."),
        setting!(matrix.homeserver_url; Network, Url, host("Synapse"), secret: false, env: Some("MM_MATRIX_HOMESERVER_URL"),
            "Homeserver URL mm-core calls (e.g. http://synapse:8008 inside docker)."),
        setting!(matrix.public_homeserver_url; Network, OptUrl, host("Synapse"), secret: false, env: Some("MM_MATRIX_PUBLIC_HOMESERVER_URL"),
            "Homeserver URL handed to clients after signup."),
        setting!(matrix.server_name; Network, Text, host("Synapse"), secret: false, env: Some("MM_MATRIX_SERVER_NAME"),
            "Matrix server name (the part after the colon in user IDs)."),
        setting!(matrix.bot_localpart; Network, Text, host("Synapse"), secret: false, env: Some("MM_MATRIX_BOT_LOCALPART"),
            "Localpart of the MatrixMedia bot user (appservice sender)."),
        setting!(sfu.livekit_url; Network, OptUrl, host("LiveKit"), secret: false, env: Some("MM_SFU_LIVEKIT_URL"),
            "LiveKit URL mm-core calls (e.g. http://livekit:7880)."),
        setting!(sfu.livekit_public_url; Network, OptText, host("LiveKit"), secret: false, env: Some("MM_SFU_LIVEKIT_PUBLIC_URL"),
            "LiveKit URL clients connect to (e.g. wss://matrix.example.org/livekit).", check: check_ws_url),
        setting!(advertising.switch_url; Network, Text, host("mm-switch"), secret: false, env: Some("MM_SWITCH_URL"),
            "mm-switch URL (e.g. http://mm-switch:7890). Empty = no media switch.", check: check_empty_or_url),
        setting!(turn.urls; Network, List, LIVE, secret: false, env: Some("MM_TURN_URLS"),
            "TURN/STUN servers handed to clients with ephemeral credentials (turn:host:3478).", check: check_turn_uris),
        setting!(turn.ttl_secs; Network, int(60, 604_800), LIVE, secret: false, env: Some("MM_TURN_TTL_SECS"),
            "Lifetime of an issued TURN credential, seconds."),
        setting!(turn.dynamic_userdb; Network, Bool, ApplyClass::Restart, secret: false, env: Some("MM_TURN_DYNAMIC_USERDB"),
            "Serve per-call TURN credentials from the turn_users table (coturn --psql-userdb) instead of HMAC-REST. Restart required: flipping invalidates the other mode's in-flight credentials."),
        setting!(turn.realm; Network, Text, host("coturn"), secret: false, env: Some("MM_TURN_REALM"),
            "coturn --realm the dynamic-userdb hmackey rows are computed for; must match exactly. Restart required."),
        // ── Streaming & Media ─────────────────────────────────────────────
        setting!(streaming.auto_end_grace_secs; Streaming, int(0, 86_400), LIVE, secret: false, env: Some("MM_STREAMING_AUTO_END_GRACE_SECS"),
            "End a stream this many seconds after it stops being live — no active mm-switch publisher and no LiveKit participants (0 = never)."),
        setting!(streaming.max_broadcast_secs; Streaming, int(0, 604_800), LIVE, secret: false, env: Some("MM_STREAMING_MAX_BROADCAST_SECS"),
            "End a broadcast this many seconds after it started, live or not, and finalise its recording (0 = no limit)."),
        setting!(tv.enabled; Streaming, Bool, LIVE, secret: false, env: None,
            "Let people watch a broadcast on a TV with Google Cast. Needs tv.cast_app_id, and an app that was built with the same number. Switching it off stops every TV that plays. More: https://github.com/MatrixMedia-Project/matrixmedia/blob/main/docs/watch-on-tv.md"),
        setting!(tv.cast_app_id; Streaming, Text, LIVE, secret: false, env: None,
            "The number of this server's TV page in Google's Cast console, such as 1A2B3C4D. Google ties it to one web address, so the number of another server does not work here.",
            check: check_cast_app_id),
        setting!(closed_accounts.mode; General, ValueKind::Choice { options: &["off", "report", "on"] }, LIVE, secret: false, env: Some("MM_CLOSED_ACCOUNTS_MODE"),
            "After somebody closed their Matrix account. on: stop their subscriptions and those to them, hide and later delete their recordings, remove their personal data. report: only log what would happen. off (default): never look; whoever closes their account goes on paying."),
        setting!(closed_accounts.keep_recordings_days; General, int(0, 3_650), LIVE, secret: false, env: Some("MM_CLOSED_ACCOUNTS_KEEP_RECORDINGS_DAYS"),
            "Delete the recordings of a closed account this many days after it was first seen closed (0 = never; they stay hidden)."),
        setting!(closed_accounts.max_new_per_run; General, int(1, 1_000_000), LIVE, secret: false, env: Some("MM_CLOSED_ACCOUNTS_MAX_NEW_PER_RUN"),
            "When one check finds more newly closed accounts than this, none of them is touched and the log says so. Raise it to confirm them."),
        setting!(streaming.switch_viewer_capacity; Fleet, int(0, 100_000), LIVE, secret: false, env: None,
            "Estimated viewers the origin mm-switch can serve (0 = not measured). Shown on Broadcast servers; nothing enforces it."),
        // ── Broadcast fleet (group Fleet: Broadcast servers → Configuration and Settings → Fleet).
        // Metering applies on restart (the meter reads it once at boot). The rest stay
        // read-only until the ops page's live controls (configuration page Phase B), except the
        // GPU-provider knobs at the end of this block, which apply live.
        setting!(fleet.mode; Fleet, ValueKind::Choice { options: &["on", "frozen", "off"] },
            bootstrap(FLEET_AT_BOOT), secret: false, env: Some("MM_FLEET_MODE"),
            "Fleet kill-switch (FR-341). on: provision nodes and place broadcasts on them. frozen (default): neither, and viewers already on a fan-out node stay. off: drain fan-out viewers back to the origin."),
        setting!(fleet.proxy_viewers; Fleet, Bool, bootstrap(FLEET_AT_BOOT), secret: false,
            env: Some("MM_FLEET_PROXY_VIEWERS"),
            "Route viewer signalling through mm-core (S1, FR-346), so a multi-node fleet can serve apps already in the stores. Off by default: every viewer join takes this path."),
        setting!(fleet.meter_interval_secs; Fleet, int(0, 86_400), RESTART, secret: false,
            env: Some("MM_EGRESS_METER_INTERVAL_SECS"),
            "How often the egress meter polls the switches' byte counters, in seconds (0 = no metering, so egress goes unrecorded)."),
        setting!(fleet.billing_enabled; Fleet, Bool, bootstrap(FLEET_AT_BOOT), secret: false,
            env: Some("MM_BILLING_ENABLED"),
            "Charge streamers' accounts for metered usage. Off by default. Usage metered while this is off is written off when it is turned on, never charged. Restart to change."),
        setting!(fleet.rating_batch; Fleet, int(1, 100_000), RESTART, secret: false, env: None,
            "Usage events priced per meter tick; the rest wait for the next tick."),
        setting!(fleet.ladder_mode; Fleet, ValueKind::Choice { options: &["observe", "degrade", "full"] },
            bootstrap(FLEET_AT_BOOT), secret: false, env: Some("MM_LADDER_MODE"),
            "How far the credit rules act once billing is on. observe (default): accounts are charged and decisions recorded; nobody is notified, refused or moved. degrade: in force: warnings are sent, an account below zero cannot start a stream, and at the end of its allowance a live stream continues from the core. full: the same as degrade, kept so a stored value loads; a stream is never ended for balance reasons. Restart to change."),
        setting!(fleet.ladder_interval_secs; Fleet, int(0, 86_400), bootstrap(FLEET_AT_BOOT), secret: false,
            env: Some("MM_LADDER_INTERVAL_SECS"),
            "How often the demotion ladder is evaluated, in seconds (0 = never, not even observe-only)."),
        setting!(fleet.ladder_batch; Fleet, int(1, 100_000), bootstrap(FLEET_AT_BOOT), secret: false, env: None,
            "Broadcasts the demotion ladder evaluates per tick."),
        setting!(fleet.wallet_currency; Fleet, Text, bootstrap(FLEET_AT_BOOT), secret: false,
            env: Some("MM_WALLET_CURRENCY"),
            "Currency of the rate card and every broadcaster wallet, lowercase ISO 4217. A wallet in another currency is refused, never converted."),
        setting!(fleet.orphan_min_age_secs; Fleet, int(0, 86_400), bootstrap(FLEET_AT_BOOT), secret: false,
            env: Some("MM_FLEET_ORPHAN_MIN_AGE_SECS"),
            "How old a machine must be before the orphan sweeper may destroy it for having no record, in seconds. A create in flight has no record yet; too short kills a broadcast's node, too long lets a real orphan bill a little longer. Default 1800."),
        setting!(fleet.create_backend_transcode; Fleet, ValueKind::Choice { options: &["api", "terraform"] }, LIVE,
            secret: false, env: None,
            "How GPU transcode servers are created. api: the fleet runner calls the provider directly and fails over by priority. terraform: the runner writes the desired set and a human applies it. Only providers with a Terraform module (Scaleway) can be used under terraform."),
        setting!(fleet.create_backend_fanout; Fleet, ValueKind::Choice { options: &["terraform", "api"] }, LIVE,
            secret: false, env: None,
            "How fan-out servers are created. terraform (default) keeps today's path; api lets the runner create them directly."),
        setting!(fleet.default_region; Fleet, ValueKind::Choice { options: &["eu", "us", "asia"] }, LIVE,
            secret: false, env: None,
            "Region a rented server is placed in until host-proximity routing exists."),
        setting!(fleet.media_path; Fleet, ValueKind::Choice { options: &["core", "relay_after_threshold", "relay_entry"] }, LIVE,
            secret: false, env: Some("MM_FLEET_MEDIA_PATH"),
            "Where live media flows. core (default): the core's own switch serves every viewer. relay_after_threshold: once a stream reaches the relay viewer threshold, its new viewers go to relay nodes. relay_entry: every viewer goes to a relay node from the start. A change applies to new streams only."),
        setting!(fleet.relay_viewer_threshold; Fleet, int(1, 100_000), LIVE, secret: false,
            env: Some("MM_FLEET_RELAY_VIEWER_THRESHOLD"),
            "Under relay_after_threshold, the viewer count at which a stream's new viewers go to relay nodes instead of the core. Default 50."),
        setting!(fleet.max_relay_nodes; Fleet, int(0, 100), LIVE, secret: false,
            env: Some("MM_FLEET_MAX_RELAY_NODES"),
            "The most relay nodes the media path may hold at once, across all streams. 0 (default) means none."),
        // Credit rules for streamers' accounts. Amounts are whole minor units of fleet.wallet_currency.
        setting!(fleet.credit_notify_before_minutes; Fleet, int(0, 1440), LIVE, secret: false,
            env: Some("MM_CREDIT_NOTIFY_BEFORE_MINUTES"),
            "How many minutes before an account runs out its streamer is warned, and how long a stop must have been announced before relays are taken away. Default 15; does nothing while billing is off."),
        setting!(fleet.credit_notify_at; Fleet, List, LIVE, secret: false, env: None,
            "Balances, in whole minor units of the wallet currency (500 = 5.00), that each send the streamer a one-off notice when the account drops below them. Empty (default) sends none; does nothing while billing is off."),
        setting!(fleet.credit_minus_allowance_minor; Fleet, int(0, 1_000_000_000), LIVE, secret: false, env: None,
            "How far below zero an ordinary account may go, in whole minor units of the wallet currency. Default 0; does nothing while billing is off."),
        setting!(fleet.credit_keep_active_threshold_minor; Fleet, int(0, 1_000_000_000), LIVE, secret: false, env: None,
            "How far below zero a keep-active account may go, in whole minor units of the wallet currency; 0 (default) means no limit. Does nothing while billing is off."),
        setting!(fleet.max_gpu_nodes; Fleet, int(0, 100), LIVE, secret: false, env: None,
            "Global cap on GPU servers rented at once, on top of each provider's own cap. 0 = rent none."),
        setting!(fleet.test_boots_per_day; Fleet, int(0, 100), LIVE, secret: false, env: None,
            "How many operator test boots may run per day. Each one rents a GPU for at most 15 minutes."),
        setting!(fleet.capacity_cooldown_secs; Fleet, int(0, 86_400), LIVE, secret: false, env: None,
            "After a zone reports no stock, how long it sits out before it is tried again, in seconds."),
        // No longer read: mm-server builds the planner policy with no per-broadcast fan-out
        // (relays come from the shared pool, bounded by fleet.max_relay_nodes). Kept, as a
        // bootstrap setting, so a stored or environment value still loads.
        setting!(fleet.max_fanout_nodes_per_broadcast; Fleet, int(0, 100), bootstrap(FLEET_AT_BOOT), secret: false, env: Some("MM_FLEET_MAX_FANOUT_NODES_PER_BROADCAST"),
            "No longer read: relays no longer come from a per-broadcast ceiling, but from one shared pool the operator pays for, which fleet.max_relay_nodes bounds. Kept so an existing value still loads."),
        setting!(fleet.fanout_image; Fleet, Text, bootstrap(FLEET_AT_BOOT), secret: false, env: Some("MM_FLEET_FANOUT_IMAGE"),
            "Docker image the runner boots on API-rented fan-out nodes (the mm-switch image the deployment runs, e.g. ghcr.io/matrixmedia-project/matrixmedia-mm-switch:0.5.4). Empty (default) means the runner refuses to rent: a box without a switch image can never join the fleet, and renting one anyway just bills. Restart to change."),
        setting!(fleet.fanout_ssh_key; Fleet, Text, bootstrap(FLEET_AT_BOOT), secret: false, env: Some("MM_FLEET_FANOUT_SSH_KEY"),
            "Hetzner SSH key installed at create time on API-rented fan-out nodes. Empty (default) means the runner refuses to rent: a box without key-only access is a security posture failure, and the key is also the emergency access to a node that never reports. Restart to change."),
        setting!(video.max_bitrate; Streaming, int(100_000, 100_000_000), LIVE, secret: false, env: Some("MM_VIDEO_MAX_BITRATE"),
            "Maximum publish bitrate, bits per second."),
        setting!(video.max_resolution_width; Streaming, int(16, 7680), LIVE, secret: false, env: Some("MM_VIDEO_MAX_WIDTH"),
            "Maximum publish width, pixels."),
        setting!(video.max_resolution_height; Streaming, int(16, 4320), LIVE, secret: false, env: Some("MM_VIDEO_MAX_HEIGHT"),
            "Maximum publish height, pixels."),
        setting!(video.max_frame_rate; Streaming, int(1, 240), LIVE, secret: false, env: Some("MM_VIDEO_MAX_FRAME_RATE"),
            "Maximum publish frame rate."),
        setting!(video.simulcast_enabled; Streaming, Bool, LIVE, secret: false, env: Some("MM_VIDEO_SIMULCAST_ENABLED"),
            "Publish several qualities so viewers get what their connection can carry."),
        setting!(e2ee.enabled; Streaming, Bool, LIVE, secret: false, env: Some("MM_E2EE_ENABLED"),
            "Offer end-to-end encrypted media."),
        setting!(e2ee.required; Streaming, Bool, LIVE, secret: false, env: Some("MM_E2EE_REQUIRED"),
            "Require end-to-end encrypted media."),
        setting!(e2ee.key_rotation_interval_secs; Streaming, int(0, 604_800), LIVE, secret: false, env: Some("MM_E2EE_KEY_ROTATION_INTERVAL_SECS"),
            "Media key rotation interval, seconds (0 = no rotation)."),
        setting!(e2ee.algorithm; Streaming, Text, LIVE, secret: false, env: Some("MM_E2EE_ALGORITHM"),
            "Media encryption algorithm advertised to clients."),
        setting!(advertising.switch_legacy_lk_source; Streaming, Bool, LIVE, secret: false, env: Some("MM_SWITCH_LEGACY_LK_SOURCE"),
            "Also subscribe mm-switch to the LiveKit room as a backup source."),
        // ── Recording & Storage ───────────────────────────────────────────
        setting!(storage.s3.endpoint; Storage, OptUrl, RESTART, secret: false, env: Some("MM_STORAGE_S3_ENDPOINT"),
            "S3 endpoint (empty = AWS)."),
        setting!(storage.s3.bucket; Storage, Text, RESTART, secret: false, env: Some("MM_STORAGE_S3_BUCKET"),
            "S3 bucket for recordings."),
        setting!(storage.s3.region; Storage, Text, RESTART, secret: false, env: Some("MM_STORAGE_S3_REGION"),
            "S3 region."),
        setting!(storage.s3.access_key; Storage, Text, RESTART, secret: true, env: Some("MM_STORAGE_S3_ACCESS_KEY"),
            "S3 access key."),
        setting!(storage.s3.secret_key; Storage, Text, RESTART, secret: true, env: Some("MM_STORAGE_S3_SECRET_KEY"),
            "S3 secret key."),
        setting!(storage.s3.path_style; Storage, Bool, RESTART, secret: false, env: Some("MM_STORAGE_S3_PATH_STYLE"),
            "Path-style bucket URLs (needed by most self-hosted S3 servers)."),
        setting!(recording.enabled; Storage, Bool, LIVE, secret: false, env: Some("MM_RECORDING_ENABLED"),
            "Allow recording streams."),
        setting!(recording.retention_days; Storage, int(0, 3650), LIVE, secret: false, env: Some("MM_RECORDING_RETENTION_DAYS"),
            "Delete recordings older than this many days (0 = keep forever)."),
        // ── Monetization ──────────────────────────────────────────────────
        setting!(monetization.enabled; Monetization, Bool, RESTART, secret: false, env: Some("MM_MONETIZATION_ENABLED"),
            "Payments on or off."),
        setting!(monetization.donations_enabled; Monetization, Bool, LIVE, secret: false, env: Some("MM_MONETIZATION_DONATIONS_ENABLED"),
            "Accept donations."),
        setting!(monetization.subscriptions_enabled; Monetization, Bool, RESTART, secret: false, env: Some("MM_MONETIZATION_SUBSCRIPTIONS_ENABLED"),
            "Offer subscriptions."),
        setting!(monetization.google_play_payments; Monetization, Bool, LIVE, secret: false, env: None,
            "Sell subscriptions and paid share links to people who installed the app from Google Play. Google wants a share of digital sales in apps from its store. When this is on, you are responsible for everything Google asks for, including reports and fees. Where it is blocked while this is off: https://github.com/MatrixMedia-Project/matrixmedia/blob/main/docs/google-play-payments.md"),
        setting!(monetization.feed_tips; Monetization, Bool, LIVE, secret: false, env: None,
            "Show \"Tip\" in the apps, on the card of a running broadcast in the Feed. This is only about that button: whether tips are accepted at all is monetization.donations_enabled. Older versions of the Android app show it in any case."),
        setting!(monetization.feed_subscriptions; Monetization, Bool, LIVE, secret: false, env: None,
            "Show \"Subscribe\" in the iPhone app, on the card of a running broadcast in the Feed. This is only about that button: whether subscriptions are sold at all is monetization.subscriptions_enabled. The Android app has no such button."),
        setting!(monetization.min_donation_cents; Monetization, int(100, 100_000_000), LIVE, secret: false, env: None,
            "Smallest donation, in cents."),
        setting!(monetization.max_donation_cents; Monetization, int(100, 100_000_000), LIVE, secret: false, env: None,
            "Largest donation, in cents."),
        setting!(monetization.lightning_sats_per_usd; Monetization,
            ValueKind::OptInt { min: *LIGHTNING_SATS_PER_USD.start(), max: *LIGHTNING_SATS_PER_USD.end() },
            LIVE, secret: false, env: None,
            "How many sats a dollar is, for Lightning tips (not the price of a bitcoin). Empty = the server finds it out: it asks mempool.space, at most every 10 minutes and only when somebody needs it. A number = always this one; keep it up to date yourself."),
        setting!(monetization.platform_fee_pct; Monetization, ValueKind::Float { min: 0.0, max: 0.5 }, LIVE, secret: false,
            env: Some("MM_MONETIZATION_PLATFORM_FEE_PCT"), "Optional platform fee on tips and subscriptions, as a fraction (0.10 = 10%). Default 0: creators keep everything."),
        setting!(monetization.creator_terms_url; Monetization, OptUrl, LIVE, secret: false, env: Some("MM_CREATOR_TERMS_URL"),
            "Public URL of your creator terms (https://…). Linked from Creator Studio and the payout-setup return page. Empty = no link."),
        setting!(monetization.subscriber_terms_url; Monetization, OptUrl, LIVE, secret: false, env: Some("MM_SUBSCRIBER_TERMS_URL"),
            "Public URL of your subscriber terms (https://…). Linked from Creator Studio and the subscription checkout return pages. Empty = no link."),
        setting!(monetization.stripe_secret_key; Monetization, Text, RESTART, secret: true, env: Some("MM_STRIPE_SECRET_KEY"),
            "Stripe secret key (sk_…)."),
        setting!(monetization.webhook_signing_secret; Monetization, Text, RESTART, secret: true, env: Some("MM_STRIPE_WEBHOOK_SECRET"),
            "Stripe webhook signing secret (whsec_…)."),
        setting!(monetization.connect_webhook_signing_secret; Monetization, Text, RESTART, secret: true, env: Some("MM_STRIPE_CONNECT_WEBHOOK_SECRET"),
            "Stripe Connect webhook signing secret (whsec_…), for events from creators' connected accounts."),
        setting!(monetization.stripe_connect_mode; Monetization, ValueKind::Choice { options: &["direct", "destination"] }, LIVE, secret: false,
            env: Some("MM_STRIPE_CONNECT_MODE"),
            "How creators connect Stripe: direct (their own account holds every payment; default) or destination (legacy: payments go through your Stripe account first). Read when a creator connects."),
        setting!(monetization.stripe_api_base; Monetization, Url,
            bootstrap("the Stripe secret key is sent to this host; change it in .env, only for a test double"),
            secret: false, env: Some("MM_STRIPE_API_BASE"),
            "Stripe API base URL (change only for a test double)."),
        setting!(monetization.lnbits_enabled; Monetization, Bool, RESTART, secret: false, env: Some("MM_LNBITS_ENABLED"),
            "Lightning payments via LNbits."),
        setting!(monetization.lnbits_url; Monetization, Text, RESTART, secret: false, env: Some("MM_LNBITS_URL"),
            "LNbits URL.", check: check_empty_or_url),
        setting!(monetization.lnbits_invoice_key; Monetization, Text, RESTART, secret: true, env: Some("MM_LNBITS_INVOICE_KEY"),
            "LNbits invoice key."),
        setting!(monetization.lnbits_admin_key; Monetization, Text, RESTART, secret: true, env: Some("MM_LNBITS_ADMIN_KEY"),
            "LNbits admin key."),
        setting!(monetization.demo_mode; Monetization, Bool, LIVE, secret: false, env: Some("MM_DEMO_MODE"),
            "Demo mode: auto-attach test Stripe accounts. Refused together with a live Stripe key."),
        setting!(monetization.mock_users; Monetization, List, RESTART, secret: false, env: Some("MM_MOCK_USERS"),
            "Per-user payments-sandbox seed: MXIDs merged into the mock allowlist at startup. Admin endpoint manages the list afterwards."),
        // ── Advertising ───────────────────────────────────────────────────
        setting!(advertising.enabled; Advertising, Bool, RESTART, secret: false, env: Some("MM_ADVERTISING_ENABLED"),
            "Ads on or off."),
        setting!(advertising.streamer_ads_enabled; Advertising, Bool, RESTART, secret: false, env: None,
            "Let streamers run their own ads."),
        setting!(advertising.platform_ads_enabled; Advertising, Bool, RESTART, secret: false, env: None,
            "Run platform ads."),
        setting!(advertising.skip_after_secs; Advertising, int(0, 120), RESTART, secret: false, env: None,
            "Viewers may skip an ad after this many seconds."),
        setting!(advertising.max_file_size_mb; Advertising, int(1, 2048), LIVE, secret: false, env: None,
            "Largest ad upload accepted, in MB."),
        setting!(advertising.max_duration_secs; Advertising, int(5, 120), LIVE, secret: false, env: None,
            "Longest ad accepted in any slot, in seconds."),
        setting!(advertising.pre_roll_max_secs; Advertising, int(5, 120), LIVE, secret: false, env: None,
            "Longest pre-roll ad accepted at upload, in seconds."),
        setting!(advertising.mid_roll_max_secs; Advertising, int(5, 120), LIVE, secret: false, env: None,
            "Longest mid-roll ad accepted at upload, in seconds."),
        setting!(advertising.min_duration_secs; Advertising, int(1, 60), LIVE, secret: false, env: None,
            "Shortest ad accepted at upload, in seconds."),
        setting!(advertising.max_ads_per_creator; Advertising, int(0, 10000), LIVE, secret: false, env: None,
            "Most ads one creator may keep (deleted ones don't count; 0 = no limit)."),
        setting!(advertising.source_retention_days; Advertising, int(0, 3650), LIVE, secret: false, env: None,
            "Days a deleted ad's original upload is kept before it is removed."),
        setting!(advertising.media_dir; Advertising, Text,
            bootstrap("a path inside the server that must match the compose mounts of mm-core and mm-media-worker"),
            secret: false, env: Some("MM_ADS_MEDIA_DIR"),
            "Directory for ad uploads inside the server (incoming/ lives here)."),
        // ── Federation ────────────────────────────────────────────────────
        setting!(federation.enabled; Federation, Bool, LIVE, secret: false, env: Some("MM_FEDERATION_ENABLED"),
            "Let users from other homeservers join streams."),
        setting!(federation.allow_list; Federation, List, LIVE, secret: false, env: Some("MM_FEDERATION_ALLOW_LIST"),
            "Only these homeservers (empty = any not denied)."),
        setting!(federation.deny_list; Federation, List, LIVE, secret: false, env: Some("MM_FEDERATION_DENY_LIST"),
            "Never these homeservers."),
        setting!(federation.directory_rooms; Federation, List, RESTART, secret: false, env: Some("MM_FEDERATION_DIRECTORY_ROOMS"),
            "Directory rooms (Matrix room ids) for federated discovery announcements."),
        setting!(federation.validation_timeout_secs; Federation, int(1, 60), LIVE, secret: false, env: Some("MM_FEDERATION_VALIDATION_TIMEOUT_SECS"),
            "Timeout for validating a remote user's token, seconds."),
        setting!(federation.validation_cache_ttl_secs; Federation, int(0, 86_400), RESTART, secret: false, env: Some("MM_FEDERATION_VALIDATION_CACHE_TTL_SECS"),
            "How long a validated remote token is trusted, seconds."),
        // ── Security ──────────────────────────────────────────────────────
        setting!(matrix.signup_rate_limit_per_ip_per_hour; Security, int(1, 10_000), LIVE, secret: false, env: Some("MM_SIGNUP_RATE_LIMIT_PER_IP_PER_HOUR"),
            "Signups allowed per IP address per hour."),
        setting!(matrix.signup_tos_current_version; Security, Text, LIVE, secret: false, env: Some("MM_SIGNUP_TOS_CURRENT_VERSION"),
            "Terms-of-service version new users accept. Apps that do not read it from the server only send v1."),
        setting!(matrix.signup_terms_url; Security, OptUrl, LIVE, secret: false, env: Some("MM_SIGNUP_TERMS_URL"),
            "Public URL of your terms of service (https://…). Apps link it at sign-up; older apps show a fixed link of their own instead. Empty = no link."),
        setting!(matrix.signup_privacy_url; Security, OptUrl, LIVE, secret: false, env: Some("MM_SIGNUP_PRIVACY_URL"),
            "Public URL of your privacy policy (https://…). Apps link it at sign-up; older apps do not show it. Empty = no link."),
        setting!(matrix.signup_ip_hash_pepper; Security, Text,
            bootstrap("Docker secret file managed by `mmctl rotate MM_SIGNUP_IP_HASH_PEPPER`"),
            secret: true, env: Some("MM_SIGNUP_IP_HASH_PEPPER"), "Pepper for hashing signup IP addresses."),
        setting!(server.admin_token; Security, Text,
            bootstrap("authenticates the dashboard itself; rotate with `mmctl rotate MM_ADMIN_TOKEN`"),
            secret: true, env: Some("MM_ADMIN_TOKEN"), "Static admin API token."),
        setting!(jwt_signing_key; Security, Text,
            bootstrap("signs every session; rotate with `mmctl rotate MM_JWT_SIGNING_KEY`"),
            secret: true, env: Some("MM_JWT_SIGNING_KEY"), "Session token signing key."),
        setting!(database.url; Security, Text, bootstrap("needed before the database can be read"),
            secret: true, env: Some("MM_DATABASE_URL"), "PostgreSQL connection URL."),
        setting!(monetization.postgres_url; Security, Text, bootstrap("needed before the database can be read"),
            secret: true, env: Some("MM_POSTGRES_URL"), "PostgreSQL connection URL (payments)."),
        setting!(matrix.as_token; Security, Text, host("Synapse"), secret: true, env: Some("MM_MATRIX_AS_TOKEN"),
            "Appservice token (Synapse appservice registration)."),
        setting!(matrix.hs_token; Security, Text, host("Synapse"), secret: true, env: Some("MM_MATRIX_HS_TOKEN"),
            "Homeserver token (Synapse appservice registration)."),
        setting!(matrix.synapse_admin_token; Security, Text, host("Synapse"), secret: true, env: Some("MM_SYNAPSE_ADMIN_TOKEN"),
            "Synapse admin access token."),
        setting!(matrix.synapse_registration_secret; Security, Text, host("Synapse"), secret: true, env: Some("MM_SYNAPSE_REGISTRATION_SHARED_SECRET"),
            "Synapse registration shared secret."),
        setting!(sfu.livekit_api_key; Security, Text, host("LiveKit"), secret: true, env: Some("MM_SFU_LIVEKIT_API_KEY"),
            "LiveKit API key."),
        setting!(sfu.livekit_api_secret; Security, Text, host("LiveKit"), secret: true, env: Some("MM_SFU_LIVEKIT_API_SECRET"),
            "LiveKit API secret."),
        setting!(advertising.switch_auth_secret; Security, Text, host("mm-switch"), secret: true, env: Some("MM_SWITCH_AUTH_SECRET"),
            "HMAC secret shared with mm-switch."),
        setting!(turn.shared_secret; Security, Text, host("coturn"), secret: true, env: Some("MM_TURN_SHARED_SECRET"),
            "coturn static-auth-secret for ephemeral TURN credentials."),
        setting!(server.alert_webhook_token; Security, Text, host("Alertmanager"), secret: true, env: Some("MM_ALERT_WEBHOOK_TOKEN"),
            "Bearer token Alertmanager sends to the alert webhook (empty = only un-proxied requests from a private network)."),
    ]
}

const NO_CONSUMER: &str = "no code reads this field";
const UNUSED_STORAGE: &str =
    "read once at startup to build the storage object; a change needs a restart";

pub(super) const EXCLUDED: &[Excluded] = &[
    Excluded { key: "sfu.timeout_seconds", reason: NO_CONSUMER },
    Excluded { key: "database.path", reason: "legacy SQLite path; mm-core boots Postgres only" },
    Excluded { key: "media.local_dir", reason: NO_CONSUMER },
    Excluded { key: "media.max_upload_bytes", reason: NO_CONSUMER },
    Excluded { key: "recording.auto_record", reason: NO_CONSUMER },
    Excluded { key: "recording.format", reason: NO_CONSUMER },
    Excluded { key: "recording.upload_to_matrix", reason: NO_CONSUMER },
    Excluded {
        key: "recording.max_duration_secs",
        reason: "no code reads this field; streaming.max_broadcast_secs bounds a recording's length",
    },
    Excluded { key: "advertising.pre_roll_enabled", reason: NO_CONSUMER },
    Excluded { key: "advertising.mid_roll_enabled", reason: NO_CONSUMER },
    Excluded { key: "advertising.mid_roll_min_interval_secs", reason: NO_CONSUMER },
    Excluded { key: "advertising.priority_mode", reason: NO_CONSUMER },
    Excluded { key: "advertising.auto_restore_timeout_secs", reason: NO_CONSUMER },
    Excluded {
        key: "monetization.stripe_publishable_key",
        reason: "only mm-payment's PaymentConfig copies it, and that is never constructed",
    },
    Excluded { key: "storage.backend", reason: UNUSED_STORAGE },
    Excluded { key: "storage.local_path", reason: UNUSED_STORAGE },
    Excluded { key: "cdn.enabled", reason: UNUSED_STORAGE },
    Excluded { key: "cdn.base_url", reason: UNUSED_STORAGE },
    Excluded { key: "cdn.signing_key", reason: UNUSED_STORAGE },
    Excluded { key: "cdn.default_ttl_secs", reason: UNUSED_STORAGE },
];
