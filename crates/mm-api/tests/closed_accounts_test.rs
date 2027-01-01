//! What happens here after somebody closed their Matrix account, over a real Postgres
//! (`just test-db`) and a stand-in homeserver whose admin interface says who is closed.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/stub_stripe_api.rs"]
mod stub_stripe_api;

use std::sync::{Arc, Mutex};

use api_server::{ApiServer, user};
use axum::http::StatusCode;
use mm_api::account_notices::SubscriberNotifier;
use mm_api::closed_accounts::{Report, Whom, check};
use mm_api::state::AppState;
use mm_core::config::{ClosedAccountsMode, Config};
use mm_db::Database;
use mm_fleet::credit_notices::CreditNotifier;
use serde_json::json;
use stub_stripe_api::StubStripeApi;
use uuid::Uuid;

/// The account the admin token of the test server belongs to.
const ADMIN: &str = "@admin:hs";

fn account_path(user: &str) -> String {
    format!("/_synapse/admin/v2/users/{user}")
}

/// Synapse says whether `user` is closed.
fn says(s: &ApiServer, user: &str, closed: bool) {
    let answer = json!({ "name": user, "deactivated": closed });
    s.homeserver.answer_get(&account_path(user), StatusCode::OK, answer);
}

async fn start_with(
    edit: impl FnOnce(&mut Config),
    replace: impl FnOnce(&mut AppState),
) -> Option<ApiServer> {
    let edit = |config: &mut Config| {
        config.matrix.server_name = "hs".into();
        config.monetization.donations_enabled = true;
        config.closed_accounts.mode = ClosedAccountsMode::On;
        edit(config);
    };
    let s = api_server::start_custom(edit, replace).await?;
    s.homeserver.answer_get("/account/whoami", StatusCode::OK, json!({ "user_id": ADMIN }));
    says(&s, ADMIN, false);
    Some(s)
}

macro_rules! server {
    ($edit:expr, $replace:expr) => {{
        let Some(s) = start_with($edit, $replace).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        s
    }};
    ($edit:expr) => {
        server!($edit, |_| {})
    };
    () => {
        server!(|_| {}, |_| {})
    };
}

/// Somebody with a row here: they follow a creator.
async fn follower(s: &ApiServer) -> String {
    let who = user("follower");
    sqlx::query("INSERT INTO mm_creator_follows (user_id, creator_user_id) VALUES ($1, $2)")
        .bind(&who)
        .bind(user("creator"))
        .execute(&s.pool)
        .await
        .expect("follow");
    who
}

/// A check that looks at `whom` only: the tests share one database.
async fn check_only(s: &ApiServer, whom: &[&String]) -> Report {
    let whom: Vec<String> = whom.iter().map(|u| u.to_string()).collect();
    check(&s.state, Whom::Only(&whom)).await
}

/// Is `who` known here as closed?
async fn known_closed(s: &ApiServer, who: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM mm_closed_accounts WHERE user_id = $1 AND reopened_at IS NULL)",
    )
    .bind(who)
    .fetch_one(&s.pool)
    .await
    .expect("closed account")
}

fn asked_about(s: &ApiServer, who: &str) -> bool {
    s.homeserver.recorded().iter().any(|r| r.path == account_path(who))
}

// ---- who is closed ------------------------------------------------------------------------

/// Whoever has nothing here but one of these is asked about too, or it would stay for good.
#[tokio::test]
async fn a_web_page_or_a_request_is_enough_to_be_asked_about() {
    let s = server!();
    for sql in [
        "INSERT INTO mm_web_pages (user_id, url) VALUES ($1, 'https://nova.example/')",
        "INSERT INTO mm_creator_pages (user_id, shown) VALUES ($1, true)",
        "WITH tier AS (INSERT INTO mm_subscription_tiers
                           (creator_user_id, tier_level, name, price_cents, needs_approval)
                       VALUES ('@of-' || $1, 1, 'Family', 0, true) RETURNING id)
         INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id)
         SELECT '@of-' || $1, $1, id FROM tier",
    ] {
        let who = user("little");
        sqlx::query(sql).bind(&who).execute(&s.pool).await.expect(sql);
        says(&s, &who, true);
        assert_eq!(check_only(&s, &[&who]).await.closed, [who]);
    }
}

#[tokio::test]
async fn a_closed_account_is_found_and_remembered() {
    let s = server!();
    let (closed, open) = (follower(&s).await, follower(&s).await);
    says(&s, &closed, true);
    says(&s, &open, false);

    let report = check_only(&s, &[&closed, &open]).await;

    assert!(report.complete);
    assert_eq!(report.closed, vec![closed.clone()]);
    assert!(known_closed(&s, &closed).await);
    assert!(!known_closed(&s, &open).await);

    let again = check_only(&s, &[&closed]).await;
    assert!(again.complete);
    assert!(again.closed.is_empty(), "not new a second time");
}

#[tokio::test]
async fn somebody_without_any_row_here_is_not_asked_about() {
    let s = server!();
    let stranger = user("stranger");
    says(&s, &stranger, true);

    assert!(check_only(&s, &[&stranger]).await.complete);

    assert!(!asked_about(&s, &stranger));
    assert!(!known_closed(&s, &stranger).await);
}

/// The local homeserver cannot speak for accounts of others.
#[tokio::test]
async fn an_account_of_another_server_is_not_asked_about() {
    let s = server!(|config| config.matrix.server_name = "elsewhere".into());
    let who = follower(&s).await;
    says(&s, &who, true);

    check_only(&s, &[&who]).await;

    assert!(!asked_about(&s, &who));
    assert!(!known_closed(&s, &who).await);
}

#[tokio::test]
async fn only_a_clear_answer_counts() {
    let s = server!();
    let cases = [
        (StatusCode::NOT_FOUND, json!({ "errcode": "M_NOT_FOUND" })),
        (StatusCode::NOT_FOUND, json!({ "deactivated": true })),
        (StatusCode::FORBIDDEN, json!({ "errcode": "M_FORBIDDEN" })),
        (StatusCode::INTERNAL_SERVER_ERROR, json!({ "deactivated": true })),
        (StatusCode::OK, json!({ "name": "no word about it" })),
        (StatusCode::OK, json!({ "deactivated": "true" })),
    ];
    for (status, answer) in cases {
        let who = follower(&s).await;
        s.homeserver.answer_get(&account_path(&who), status, answer.clone());
        let report = check_only(&s, &[&who]).await;
        assert!(report.closed.is_empty(), "{status} {answer}");
        assert!(!known_closed(&s, &who).await, "{status} {answer}");
    }
}

/// Behind a proxy that hides the admin interface, or with a wrong token, every account looks
/// unknown. The one account that is certainly there says whether the answers mean anything.
#[tokio::test]
async fn nothing_happens_unless_the_admin_account_itself_is_seen_open() {
    let s = server!();
    let who = follower(&s).await;
    says(&s, &who, true);
    let not_found = json!({ "errcode": "M_NOT_FOUND" });
    s.homeserver.answer_get(&account_path(ADMIN), StatusCode::NOT_FOUND, not_found);

    let report = check_only(&s, &[&who]).await;

    assert!(!report.complete);
    assert!(!known_closed(&s, &who).await);
}

#[tokio::test]
async fn without_an_admin_token_nobody_is_asked_about() {
    let s = server!(|config| config.matrix.synapse_admin_token = String::new());
    let who = follower(&s).await;
    says(&s, &who, true);

    assert!(!check_only(&s, &[&who]).await.complete);

    assert!(!asked_about(&s, &who));
}

// ---- how careful it is --------------------------------------------------------------------

#[tokio::test]
async fn switched_off_it_does_not_even_look() {
    let s = server!(|config| config.closed_accounts.mode = ClosedAccountsMode::Off);
    let who = follower(&s).await;
    says(&s, &who, true);

    assert!(check_only(&s, &[&who]).await.complete, "no alarm about it");

    assert!(!asked_about(&s, &who));
}

#[tokio::test]
async fn a_report_names_the_closed_account_and_changes_nothing() {
    let s = server!(|config| config.closed_accounts.mode = ClosedAccountsMode::Report);
    let who = follower(&s).await;
    says(&s, &who, true);

    broadcast(&s, &who).await;

    let report = check_only(&s, &[&who]).await;

    assert_eq!(report.closed, vec![who.clone()]);
    let has = &report.would_touch[0];
    assert_eq!((has.user_id.as_str(), has.recordings, has.pays_for), (who.as_str(), 1, 0));
    assert!(!known_closed(&s, &who).await);
}

/// The first report of an old server names many. It is what the operator decides by, so it says
/// what each of them has here.
#[tokio::test]
async fn a_report_is_complete_also_when_there_are_too_many_to_be_touched() {
    let s = server!(|config| {
        config.closed_accounts.mode = ClosedAccountsMode::Report;
        config.closed_accounts.max_new_per_run = 1;
    });
    let (a, b) = (follower(&s).await, follower(&s).await);
    says(&s, &a, true);
    says(&s, &b, true);

    let report = check_only(&s, &[&a, &b]).await;

    let mut both = vec![a.clone(), b.clone()];
    both.sort();
    let named: Vec<String> = report.would_touch.iter().map(|t| t.user_id.clone()).collect();
    assert_eq!(named, both);
    assert!(!known_closed(&s, &a).await && !known_closed(&s, &b).await);
}

/// A homeserver that suddenly calls everybody closed is more likely wrong than right.
#[tokio::test]
async fn too_many_newly_closed_at_once_wait_for_the_operator() {
    let s = server!(|config| config.closed_accounts.max_new_per_run = 1);
    let known = follower(&s).await;
    says(&s, &known, true);
    assert!(check_only(&s, &[&known]).await.complete, "one is not too many");
    let (a, b) = (follower(&s).await, follower(&s).await);
    says(&s, &a, true);
    says(&s, &b, true);

    let report = check_only(&s, &[&known, &a, &b]).await;

    assert!(!report.complete, "the operator has to notice");
    assert!(report.closed.is_empty());
    let mut held = vec![a.clone(), b.clone()];
    held.sort();
    assert_eq!(report.held, held);
    assert!(!known_closed(&s, &a).await && !known_closed(&s, &b).await);
    assert!(known_closed(&s, &known).await, "who was known before is not held");
}

#[tokio::test]
async fn an_account_that_is_open_again_is_no_longer_known_as_closed() {
    let s = server!();
    let who = follower(&s).await;
    says(&s, &who, true);
    check_only(&s, &[&who]).await;
    // Their rows here may be gone by then: they are looked at all the same.
    sqlx::query("DELETE FROM mm_creator_follows WHERE user_id = $1")
        .bind(&who)
        .execute(&s.pool)
        .await
        .unwrap();

    says(&s, &who, false);
    let report = check_only(&s, &[&who]).await;
    assert_eq!(report.reopened, vec![who.clone()]);
    assert!(!known_closed(&s, &who).await);

    says(&s, &who, true);
    let report = check_only(&s, &[&who]).await;
    assert!(report.closed.is_empty(), "nothing of theirs is left here to clean up");
}

// ---- money --------------------------------------------------------------------------------

/// Keeps what the bot was asked to say. Refuses while `broken`; `then` runs after a message.
#[derive(Default)]
struct Bot {
    said: Mutex<Vec<(String, String)>>,
    refused: Mutex<usize>,
    broken: Mutex<bool>,
    then: Mutex<Option<Box<dyn Fn() + Send>>>,
}

#[async_trait::async_trait]
impl CreditNotifier for Bot {
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String> {
        if *self.broken.lock().unwrap() {
            *self.refused.lock().unwrap() += 1;
            return Err("the homeserver is away".into());
        }
        self.said.lock().unwrap().push((user_id.into(), text.into()));
        if let Some(then) = &*self.then.lock().unwrap() {
            then();
        }
        Ok(())
    }
}

impl Bot {
    fn told(&self, who: &str) -> Vec<String> {
        let said = self.said.lock().unwrap();
        said.iter().filter(|(to, _)| to == who).map(|(_, text)| text.clone()).collect()
    }
}

struct Shop {
    s: ApiServer,
    stripe: StubStripeApi,
    bot: Arc<Bot>,
}

async fn shop(
    edit: impl FnOnce(&mut Config),
    replace: impl FnOnce(&mut AppState),
) -> Option<Shop> {
    let stripe = StubStripeApi::start().await;
    let bot = Arc::new(Bot::default());
    let s = start_with(edit, |state| {
        state.stripe_client = Some(stripe::Client::from_url(stripe.base().as_str(), "sk_test_stub"));
        state.subscriber_notifier = Some(SubscriberNotifier::new(bot.clone()));
        replace(state);
    })
    .await?;
    Some(Shop { s, stripe, bot })
}

macro_rules! shop {
    ($edit:expr, $replace:expr) => {{
        let Some(shop) = shop($edit, $replace).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        shop
    }};
    () => {
        shop!(|_| {}, |_| {})
    };
}

/// A creator who sells subscriptions on their own Stripe account.
struct Creator {
    id: String,
    account: String,
    tier: Uuid,
}

struct Sub {
    id: Uuid,
    stripe_id: String,
}

fn stripe_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

impl Shop {
    async fn creator(&self) -> Creator {
        let id = user("creator");
        let account = stripe_id("acct");
        sqlx::query(
            "INSERT INTO mm_creator_profiles
                (user_id, display_name, stripe_account_id, stripe_connect_mode, onboarding_complete,
                 lightning_address)
             VALUES ($1, 'Ada', $2, 'direct', true, 'ada@wallet.example')",
        )
        .bind(&id)
        .bind(&account)
        .execute(&self.s.pool)
        .await
        .expect("creator profile");
        let tier = self.tier(&id, 1).await;
        Creator { id, account, tier }
    }

    async fn tier(&self, creator: &str, level: i32) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO mm_subscription_tiers (creator_user_id, tier_level, name, price_cents, currency)
             VALUES ($1, $2, 'Gold', 500, 'usd') RETURNING id",
        )
        .bind(creator)
        .bind(level)
        .fetch_one(&self.s.pool)
        .await
        .expect("tier")
    }

    /// `who` pays `creator`, here and at Stripe, for a period that ends in `days`.
    async fn sub(&self, who: &str, creator: &Creator, status: &str, days: i32) -> Sub {
        let stripe_id = stripe_id("sub");
        let ends = chrono::Utc::now() + chrono::Duration::days(days.into());
        let account = Some(creator.account.as_str());
        self.stripe.put_subscription_in(account, &stripe_id, status, false, ends.timestamp(), "price_x");
        let id = self.row(who, creator, status, &stripe_id, ends).await;
        Sub { id, stripe_id }
    }

    async fn row(
        &self,
        who: &str,
        creator: &Creator,
        status: &str,
        stripe_id: &str,
        ends: chrono::DateTime<chrono::Utc>,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO mm_subscriptions
                (subscriber_user_id, creator_user_id, tier_id, status, stripe_subscription_id,
                 current_period_end, stripe_account_id, past_due_since)
             VALUES ($1, $2, $3, $4, $5, $6, $7, CASE WHEN $4 = 'past_due' THEN now() END)
             RETURNING id",
        )
        .bind(who)
        .bind(&creator.id)
        .bind(creator.tier)
        .bind(status)
        .bind(stripe_id)
        .bind(ends)
        .bind(&creator.account)
        .fetch_one(&self.s.pool)
        .await
        .expect("subscription")
    }

    /// Status, and whether it ends with the paid period.
    async fn state(&self, id: Uuid) -> (String, bool) {
        sqlx::query_as("SELECT status, cancel_at_period_end FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .fetch_one(&self.s.pool)
            .await
            .expect("subscription state")
    }

    /// What Stripe was asked about the subscription, besides reading it.
    fn asked_of_stripe(&self, sub: &Sub) -> Vec<String> {
        let path = format!("/v1/subscriptions/{}", sub.stripe_id);
        let all = self.stripe.requests().into_iter();
        all.filter(|(m, p, _)| *p == path && m != "GET").map(|(m, _, _)| m).collect()
    }
}

/// As if `who` had been seen closed for the first time so many hours earlier.
async fn hours_pass(s: &ApiServer, who: &str, hours: i32) {
    let moved = sqlx::query(
        "UPDATE mm_closed_accounts SET first_seen_at = first_seen_at - make_interval(hours => $2)
          WHERE user_id = $1",
    )
    .bind(who)
    .bind(hours)
    .execute(&s.pool)
    .await
    .expect("move the first sight");
    assert_eq!(moved.rows_affected(), 1, "{who} is not known as closed");
}

fn ends_with_the_paid_period() -> (String, bool) {
    ("active".into(), true)
}

/// Whoever closes the account must not go on paying.
#[tokio::test]
async fn what_a_closed_account_pays_for_ends_with_the_paid_period() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &fan, true);

    let report = check_only(&shop.s, &[&fan]).await;

    assert!(report.complete);
    assert_eq!(shop.state(sub.id).await, ends_with_the_paid_period());
    assert_eq!(shop.asked_of_stripe(&sub), ["POST"], "Stripe charges no further month");
    check_only(&shop.s, &[&fan]).await;
    assert_eq!(shop.asked_of_stripe(&sub).len(), 1, "once is enough");
    assert!(shop.bot.told(&fan).is_empty());
}

/// Stripe goes on trying a failed payment, so that one ends now.
#[tokio::test]
async fn a_failed_payment_of_a_closed_account_is_not_tried_again() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "past_due", 20).await;
    says(&shop.s, &fan, true);

    check_only(&shop.s, &[&fan]).await;

    assert_eq!(shop.state(sub.id).await.0, "cancelled");
    assert_eq!(shop.asked_of_stripe(&sub), ["DELETE"]);
}

#[tokio::test]
async fn a_checkout_left_open_by_a_closed_account_can_no_longer_be_paid() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let session = stripe_id("cs_test");
    shop.stripe.put_checkout_session_in(Some(&creator.account), &session, "open", None);
    let ends = chrono::Utc::now() + chrono::Duration::days(30);
    let id = shop.row(&fan, &creator, "incomplete", &session, ends).await;
    says(&shop.s, &fan, true);

    check_only(&shop.s, &[&fan]).await;

    assert_eq!(shop.state(id).await.0, "cancelled");
    assert_eq!(shop.stripe.checkout_session_status(&session), "expired");
}

#[tokio::test]
async fn who_pays_a_closed_creator_pays_no_further_month_and_is_told_a_day_later() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    says(&shop.s, &fan, false);

    check_only(&shop.s, &[&creator.id, &fan]).await;

    assert_eq!(shop.state(sub.id).await, ends_with_the_paid_period());
    assert_eq!(shop.asked_of_stripe(&sub), ["POST"]);
    hours_pass(&shop.s, &creator.id, 23).await;
    check_only(&shop.s, &[&creator.id]).await;
    assert!(shop.bot.told(&fan).is_empty(), "it may still turn out to be a mistake");

    hours_pass(&shop.s, &creator.id, 2).await;
    check_only(&shop.s, &[&creator.id]).await;
    let ends = (chrono::Utc::now() + chrono::Duration::days(20)).format("%Y-%m-%d");
    assert_eq!(
        shop.bot.told(&fan),
        [format!(
            "Ada's account is closed, and their broadcasts and recordings are no longer available. \
             Your subscription will not renew; it ends on {ends}. For payments already made, use \
             the link in your Stripe receipt."
        )]
    );
    check_only(&shop.s, &[&creator.id]).await;
    assert_eq!(shop.bot.told(&fan).len(), 1, "told once");
}

/// Two rows, one person: a room's tier and one for all rooms.
#[tokio::test]
async fn a_subscriber_with_two_subscriptions_is_told_once() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    shop.sub(&fan, &creator, "active", 20).await;
    let second = shop.sub(&user("tmp"), &creator, "past_due", 5).await;
    sqlx::query("UPDATE mm_subscriptions SET subscriber_user_id = $2, room_id = '!r:hs' WHERE id = $1")
        .bind(second.id)
        .bind(&fan)
        .execute(&shop.s.pool)
        .await
        .unwrap();
    says(&shop.s, &creator.id, true);

    check_only(&shop.s, &[&creator.id]).await;
    hours_pass(&shop.s, &creator.id, 25).await;
    check_only(&shop.s, &[&creator.id]).await;

    let told = shop.bot.told(&fan);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("it ends on"), "one of them still runs: {told:?}");
}

/// A subscriber whose room cannot be made must not keep the alarm on for ever.
#[tokio::test]
async fn who_cannot_be_told_is_given_up_after_two_weeks() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    check_only(&shop.s, &[&creator.id]).await;
    *shop.bot.broken.lock().unwrap() = true;

    hours_pass(&shop.s, &creator.id, 25).await;
    assert!(!check_only(&shop.s, &[&creator.id]).await.complete);
    hours_pass(&shop.s, &creator.id, 14 * 24).await;
    assert!(check_only(&shop.s, &[&creator.id]).await.complete);
}

/// It is the bot then, and hundreds of others would each cost the time of one more try.
#[tokio::test]
async fn after_three_failures_the_other_subscribers_wait_for_the_next_check() {
    let shop = shop!();
    let creator = shop.creator().await;
    for _ in 0..5 {
        shop.sub(&user("fan"), &creator, "active", 20).await;
    }
    says(&shop.s, &creator.id, true);
    check_only(&shop.s, &[&creator.id]).await;
    hours_pass(&shop.s, &creator.id, 25).await;

    *shop.bot.broken.lock().unwrap() = true;
    check_only(&shop.s, &[&creator.id]).await;
    assert_eq!(*shop.bot.refused.lock().unwrap(), 3);

    *shop.bot.broken.lock().unwrap() = false;
    check_only(&shop.s, &[&creator.id]).await;
    assert_eq!(shop.bot.said.lock().unwrap().len(), 5);
}

/// Telling many subscribers can take long. Nobody else may go on paying meanwhile.
#[tokio::test]
async fn all_payments_are_stopped_before_anybody_is_told() {
    let shop = shop!();
    // Accounts are taken in the order of their names.
    let (creator, fan, last) = (shop.creator().await, user("fan"), user("zz-last"));
    shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    check_only(&shop.s, &[&creator.id]).await;
    hours_pass(&shop.s, &creator.id, 25).await;
    let other = shop.creator().await;
    let sub = shop.sub(&last, &other, "active", 20).await;
    says(&shop.s, &last, true);
    let (stripe, path) = (shop.stripe.clone(), format!("/v1/subscriptions/{}", sub.stripe_id));
    let stopped_before = Arc::new(Mutex::new(None));
    let seen = stopped_before.clone();
    *shop.bot.then.lock().unwrap() = Some(Box::new(move || {
        let stopped = stripe.requests().iter().any(|(m, p, _)| m == "POST" && *p == path);
        *seen.lock().unwrap() = Some(stopped);
    }));

    check_only(&shop.s, &[&creator.id, &last]).await;

    assert_eq!(*stopped_before.lock().unwrap(), Some(true));
}

/// Nobody is told about something that was over anyway, or that they ended themselves, or
/// whose own account is closed.
#[tokio::test]
async fn who_has_nothing_to_lose_is_not_told() {
    let shop = shop!();
    let creator = shop.creator().await;
    let (late, left, gone) = (user("late"), user("left"), user("gone"));
    let over = shop.sub(&late, &creator, "active", -200).await;
    let ending = shop.sub(&left, &creator, "active", 20).await;
    sqlx::query("UPDATE mm_subscriptions SET cancel_at_period_end = true WHERE id = $1")
        .bind(ending.id)
        .execute(&shop.s.pool)
        .await
        .unwrap();
    shop.sub(&gone, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    says(&shop.s, &gone, true);

    check_only(&shop.s, &[&creator.id, &gone]).await;
    hours_pass(&shop.s, &creator.id, 25).await;
    check_only(&shop.s, &[&creator.id, &gone]).await;

    assert_eq!(shop.asked_of_stripe(&over), ["POST"], "Stripe may still charge it");
    assert!(shop.asked_of_stripe(&ending).is_empty(), "their own cancellation stands");
    for who in [&late, &left, &gone] {
        assert!(shop.bot.told(who).is_empty(), "{who}");
    }
}

#[tokio::test]
async fn what_stripe_does_not_take_is_tried_again() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &fan, true);
    shop.stripe.fail_next_on("POST", 5);

    let report = check_only(&shop.s, &[&fan]).await;
    assert!(!report.complete, "somebody may go on paying: the operator has to notice");
    assert_eq!(shop.state(sub.id).await, ("active".into(), false), "not ended here alone");

    shop.stripe.fail_next_on("POST", 0);
    assert!(check_only(&shop.s, &[&fan]).await.complete);
    assert_eq!(shop.state(sub.id).await, ends_with_the_paid_period());
}

/// The creator went to another Stripe account and disconnected the old one: nobody here can
/// reach what is left there. That is said once, and does not fail for ever.
#[tokio::test]
async fn what_is_left_on_a_lost_stripe_account_ends_here_and_nobody_is_told() {
    let shop = shop!();
    let (creator, fan, old_fan) = (shop.creator().await, user("fan"), user("old-fan"));
    let session = stripe_id("cs_test");
    let ends = chrono::Utc::now() + chrono::Duration::days(20);
    let unpaid = shop.row(&fan, &creator, "incomplete", &session, ends).await;
    let paid = shop.sub(&old_fan, &creator, "active", 20).await;
    let failed = shop.sub(&user("late"), &creator, "past_due", 20).await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_account_id = $2 WHERE user_id = $1")
        .bind(&creator.id)
        .bind(stripe_id("acct"))
        .execute(&shop.s.pool)
        .await
        .unwrap();
    shop.stripe.lose_account(&creator.account);
    says(&shop.s, &creator.id, true);

    assert!(check_only(&shop.s, &[&creator.id]).await.complete);

    assert_eq!(shop.state(unpaid).await.0, "cancelled");
    assert_eq!(shop.state(paid.id).await, ends_with_the_paid_period());
    assert_eq!(shop.state(failed.id).await.0, "cancelled");
    hours_pass(&shop.s, &creator.id, 25).await;
    check_only(&shop.s, &[&creator.id]).await;
    let said = shop.bot.said.lock().unwrap().clone();
    assert!(said.is_empty(), "Stripe may go on charging them: {said:?}");
}

/// The old account is another matter while it is still connected.
#[tokio::test]
async fn a_passing_failure_on_an_old_stripe_account_is_tried_again() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    sqlx::query("UPDATE mm_creator_profiles SET stripe_account_id = $2 WHERE user_id = $1")
        .bind(&creator.id)
        .bind(stripe_id("acct"))
        .execute(&shop.s.pool)
        .await
        .unwrap();
    says(&shop.s, &fan, true);
    shop.stripe.fail_next_on("POST", 5);

    assert!(!check_only(&shop.s, &[&fan]).await.complete);
    assert_eq!(shop.state(sub.id).await, ("active".into(), false));
}

/// A creator who disconnected Stripe before: the bot said then that Stripe goes on charging,
/// and must not say the opposite now.
#[tokio::test]
async fn who_was_told_about_the_disconnected_stripe_account_is_not_told_the_opposite() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "past_due", 20).await;
    sqlx::query(
        "UPDATE mm_subscriptions SET disconnect_notice_sent_at = now(), cancel_at_period_end = true
          WHERE id = $1",
    )
    .bind(sub.id)
    .execute(&shop.s.pool)
    .await
    .unwrap();
    says(&shop.s, &creator.id, true);

    check_only(&shop.s, &[&creator.id]).await;
    hours_pass(&shop.s, &creator.id, 25).await;
    check_only(&shop.s, &[&creator.id]).await;

    assert!(shop.bot.told(&fan).is_empty());
}

/// Ending it here alone would hide that Stripe goes on charging.
#[tokio::test]
async fn without_a_stripe_client_a_real_subscription_is_left_and_reported() {
    let shop = shop!(|_| {}, |state| state.stripe_client = None);
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "past_due", 20).await;
    says(&shop.s, &fan, true);

    assert!(!check_only(&shop.s, &[&fan]).await.complete);

    assert_eq!(shop.state(sub.id).await.0, "past_due");
    assert!(known_closed(&shop.s, &fan).await);
}

/// Subscriptions from before the operator switched payments off still run at Stripe.
#[tokio::test]
async fn it_stops_payments_also_while_payments_are_switched_off_here() {
    let shop = shop!(|config| config.monetization.enabled = false, |state| {
        state.payments_on = false;
        state.entitlement_service = None;
    });
    let (creator, fan) = (shop.creator().await, user("fan"));
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &fan, true);

    check_only(&shop.s, &[&fan]).await;

    assert_eq!(shop.asked_of_stripe(&sub), ["POST"]);
}

#[tokio::test]
async fn a_message_the_bot_could_not_send_is_sent_later() {
    let shop = shop!();
    let (creator, fan) = (shop.creator().await, user("fan"));
    shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    check_only(&shop.s, &[&creator.id]).await;
    hours_pass(&shop.s, &creator.id, 25).await;

    *shop.bot.broken.lock().unwrap() = true;
    check_only(&shop.s, &[&creator.id]).await;
    *shop.bot.broken.lock().unwrap() = false;
    check_only(&shop.s, &[&creator.id]).await;

    assert_eq!(shop.bot.told(&fan).len(), 1);
}

#[tokio::test]
async fn nobody_can_start_paying_a_closed_creator() {
    let shop = shop!();
    let (creator, fan, new_fan) = (shop.creator().await, user("fan"), user("new-fan"));
    let other_tier = shop.tier(&creator.id, 2).await;
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    says(&shop.s, &creator.id, true);
    check_only(&shop.s, &[&creator.id]).await;
    // The tip page of a broadcast that is somehow still there.
    let (_, room) = shop.s.room().await;
    let stream = shop.s.stream(room, &creator.id, None).await;

    let tries = [
        (&new_fan, "/subscriptions".to_string(), json!({ "tier_id": creator.tier })),
        (&fan, format!("/subscriptions/{}/resume", sub.id), json!({})),
        (&fan, format!("/subscriptions/{}/change-tier", sub.id), json!({ "tier_id": other_tier })),
        (
            &fan,
            "/donations".to_string(),
            json!({ "stream_id": stream.id, "amount_cents": 500, "currency": "usd", "payment_provider": "stripe" }),
        ),
    ];
    for (who, path, body) in tries {
        let (status, answer) = shop.s.call("POST", &path, Some(who), Some(body)).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{path}: {answer}");
        assert!(answer.to_string().contains("account is closed"), "{path}: {answer}");
    }
    assert_eq!(shop.state(sub.id).await, ends_with_the_paid_period());
}

// ---- what they made and what is stored about them -----------------------------------------

async fn moderation(s: &ApiServer, who: &str) -> Option<(bool, Option<String>)> {
    sqlx::query_as("SELECT suspended, reason FROM mm_user_moderation WHERE user_id = $1")
        .bind(who)
        .fetch_optional(&s.pool)
        .await
        .expect("moderation row")
}

/// The mark keeps them out everywhere a suspension does, and goes when the account is open
/// again, but never one that a moderator set.
#[tokio::test]
async fn a_closed_account_is_marked_and_the_mark_is_taken_back() {
    let s = server!();
    let (who, banned) = (follower(&s).await, follower(&s).await);
    let marked = mm_db::moderation_db::set_user_suspended(&s.pool, &banned, true, "@mod:hs", "spam");
    marked.await.unwrap();
    says(&s, &who, true);
    says(&s, &banned, true);

    check_only(&s, &[&who, &banned]).await;
    let ours = (true, Some("deactivated in Synapse".to_string()));
    let theirs = (true, Some("spam".to_string()));
    assert_eq!(moderation(&s, &who).await, Some(ours));
    assert_eq!(moderation(&s, &banned).await, Some(theirs.clone()));

    says(&s, &who, false);
    says(&s, &banned, false);
    check_only(&s, &[&who, &banned]).await;
    assert!(!moderation(&s, &who).await.unwrap().0);
    assert_eq!(moderation(&s, &banned).await, Some(theirs));
}

async fn recording(s: &ApiServer, id: &str) -> (String, bool) {
    sqlx::query_as("SELECT status, hidden FROM mm_recordings WHERE id = $1")
        .bind(id)
        .fetch_one(&s.pool)
        .await
        .expect("recording")
}

/// A finished broadcast of `host` with its recording; the recording's id.
async fn broadcast(s: &ApiServer, host: &str) -> String {
    let (_, room) = s.room().await;
    let stream = s.stream(room, host, None).await;
    let recording = s.recording(&stream, None).await;
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&stream.id)
        .execute(&s.pool)
        .await
        .expect("end the stream");
    recording.id
}

#[tokio::test]
async fn recordings_are_hidden_at_once_and_come_back_with_the_account() {
    let s = server!();
    let host = user("host");
    let (shown, hidden_before) = (broadcast(&s, &host).await, broadcast(&s, &host).await);
    let hidden_since = broadcast(&s, &host).await;
    s.db.set_recording_hidden(&hidden_before, true).await.unwrap();
    says(&s, &host, true);

    check_only(&s, &[&host]).await;
    assert_eq!(recording(&s, &shown).await, ("ready".into(), true));
    sqlx::query(
        "INSERT INTO mm_moderation_actions (action_type, target_type, target_id, operator_id, reason)
         VALUES ('hide_recording', 'recording', $1, '@mod:hs', 'nudity')",
    )
    .bind(&hidden_since)
    .execute(&s.pool)
    .await
    .unwrap();

    says(&s, &host, false);
    check_only(&s, &[&host]).await;
    assert_eq!(recording(&s, &shown).await, ("ready".into(), false));
    for id in [&hidden_before, &hidden_since] {
        assert_eq!(recording(&s, id).await, ("ready".into(), true), "a moderator hid it");
    }
}

#[tokio::test]
async fn recordings_are_deleted_after_the_days_the_operator_chose() {
    let s = server!(|config| config.closed_accounts.keep_recordings_days = 3);
    let host = user("host");
    let id = broadcast(&s, &host).await;
    says(&s, &host, true);
    check_only(&s, &[&host]).await;

    hours_pass(&s, &host, 71).await;
    check_only(&s, &[&host]).await;
    assert_eq!(recording(&s, &id).await.0, "ready");

    hours_pass(&s, &host, 2).await;
    check_only(&s, &[&host]).await;
    assert_eq!(recording(&s, &id).await.0, "deleted");
}

#[tokio::test]
async fn with_zero_days_recordings_stay_hidden_for_good() {
    let s = server!(|config| config.closed_accounts.keep_recordings_days = 0);
    let host = user("host");
    let id = broadcast(&s, &host).await;
    says(&s, &host, true);
    check_only(&s, &[&host]).await;

    hours_pass(&s, &host, 24 * 400).await;
    check_only(&s, &[&host]).await;

    assert_eq!(recording(&s, &id).await, ("ready".into(), true));
}

#[tokio::test]
async fn a_running_broadcast_of_a_closed_account_ends() {
    let s = server!();
    let host = user("host");
    let (_, room) = s.room().await;
    let stream = s.stream(room, &host, None).await;
    let recording_id = s.recording(&stream, None).await.id;
    sqlx::query("UPDATE mm_recordings SET status = 'recording', hidden = true WHERE id = $1")
        .bind(&recording_id)
        .execute(&s.pool)
        .await
        .expect("a moderator hid the recording that is being made");
    says(&s, &host, true);

    check_only(&s, &[&host]).await;

    let status: String = sqlx::query_scalar("SELECT status FROM mm_streams WHERE id = $1")
        .bind(&stream.id)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(status, "ended");
    says(&s, &host, false);
    check_only(&s, &[&host]).await;
    assert!(recording(&s, &recording_id).await.1, "still hidden, as the moderator wanted");
}

/// How many rows `sql` counts for `who`.
async fn rows(s: &ApiServer, sql: &str, who: &str) -> i64 {
    sqlx::query_scalar(sql).bind(who).fetch_one(&s.pool).await.expect(sql)
}

/// Keys and links work without signing in, so they cannot wait.
#[tokio::test]
async fn keys_and_links_stop_working_at_once() {
    let s = server!();
    let who = user("host");
    let key = mm_db::ingest_db::generate_key();
    mm_db::ingest_db::upsert_key(&s.pool, &who, &key, None).await.expect("stream key");
    sqlx::query(
        "INSERT INTO mm_creator_keys (id, creator_user_id, label, key_hash, key_prefix, scopes)
         VALUES (gen_random_uuid(), $1, 'OBS', md5($1), 'mm_live_x', 'ingest.publish')",
    )
    .bind(&who)
    .execute(&s.pool)
    .await
    .expect("creator key");
    sqlx::query(
        "INSERT INTO mm_overlay_tokens (id, creator_user_id, token_hash, token_prefix)
         VALUES (gen_random_uuid(), $1, md5($1), 'x')",
    )
    .bind(&who)
    .execute(&s.pool)
    .await
    .expect("overlay token");
    sqlx::query(
        "INSERT INTO mm_share_grants (id, kind, target_id, created_by, expires_at)
         VALUES (gen_random_uuid(), 'recording', 'x', $1, now() + interval '1 day')",
    )
    .bind(&who)
    .execute(&s.pool)
    .await
    .expect("share link");
    says(&s, &who, true);

    check_only(&s, &[&who]).await;

    for (table, owner) in [
        ("mm_ingest_keys", "creator_user_id"),
        ("mm_creator_keys", "creator_user_id"),
        ("mm_overlay_tokens", "creator_user_id"),
        ("mm_share_grants", "created_by"),
    ] {
        let sql = format!("SELECT count(*) FROM {table} WHERE {owner} = $1 AND revoked_at IS NULL");
        assert_eq!(rows(&s, &sql, &who).await, 0, "{table}");
    }
}

/// Without a Stripe key a subscription for money cannot be stopped. A free one can: Stripe knows
/// nothing of it, and no month is left to run out.
#[tokio::test]
async fn a_free_subscription_ends_with_either_account() {
    let s = server!();
    for closes in ["creator", "subscriber"] {
        let (creator, fan) = (user("creator"), user("fan"));
        let id: uuid::Uuid = sqlx::query_scalar(
            "WITH tier AS (
                 INSERT INTO mm_subscription_tiers
                     (creator_user_id, tier_level, name, price_cents, currency, perks_json, is_active)
                 VALUES ($1, 1, 'Free', 0, 'usd', '[]'::jsonb, true) RETURNING id)
             INSERT INTO mm_subscriptions
                 (subscriber_user_id, creator_user_id, tier_id, status, is_free, current_period_end)
             SELECT $2, $1, id, 'active', true, now() + interval '20 days' FROM tier RETURNING id",
        )
        .bind(&creator)
        .bind(&fan)
        .fetch_one(&s.pool)
        .await
        .expect("a free subscription");
        let gone = if closes == "creator" { &creator } else { &fan };
        says(&s, gone, true);
        assert!(check_only(&s, &[gone]).await.complete, "{closes}: nothing is left to try again");
        let status: String = sqlx::query_scalar("SELECT status FROM mm_subscriptions WHERE id = $1")
            .bind(id)
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled", "{closes}");
    }
}

#[tokio::test]
async fn personal_data_goes_after_a_day_and_payment_records_stay() {
    let shop = shop!();
    let (s, creator) = (&shop.s, shop.creator().await);
    let who = &creator.id;
    let fan = user("fan");
    let sub = shop.sub(&fan, &creator, "active", 20).await;
    sqlx::query(
        "INSERT INTO mm_ad_creatives (id, owner_type, owner_id, title, placement, duration_secs,
                                      storage_key, file_size_bytes)
         VALUES ('ad-closed-test', 'platform', 'x', 'x', 'any', 5, 'x', 1) ON CONFLICT DO NOTHING",
    )
    .execute(&s.pool)
    .await
    .expect("an ad");
    for sql in [
        "INSERT INTO mm_creator_follows (user_id, creator_user_id) VALUES ($1, '@x:hs')",
        "INSERT INTO mm_follow_rooms (follower_user_id, creator_user_id, room_id) VALUES ($1, '@x:hs', '!f:hs')",
        "INSERT INTO mm_creator_defaults (creator_user_id) VALUES ($1)",
        "INSERT INTO mm_web_pages (user_id, url) VALUES ($1, 'https://nova.example/')",
        "INSERT INTO mm_creator_pages (user_id, shown, about) VALUES ($1, true, 'Me')",
        "INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id)
         SELECT $1, '@asks:' || $1, id FROM mm_subscription_tiers LIMIT 1",
        "INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id)
         SELECT '@asked:hs', $1, id FROM mm_subscription_tiers LIMIT 1",
        "INSERT INTO mm_creator_blocks (creator_user_id, blocked_user_id) VALUES ($1, '@x:hs')",
        "INSERT INTO mm_creator_blocks (creator_user_id, blocked_user_id) VALUES ('@x:hs', $1)",
        "INSERT INTO mm_account_rooms (user_id, room_id) VALUES ($1, '!a:hs')",
        "INSERT INTO mm_ingest_recording (creator_user_id, enabled) VALUES ($1, true)",
        "INSERT INTO mm_tvs (user_id, stream_id, viewer_id, secret_hash, name, host_name)
         SELECT $1, id, 'v' || $1, sha256(convert_to($1, 'UTF8')), 'Den', 'Nova' FROM mm_streams LIMIT 1",
        "INSERT INTO mm_donations (stream_id, donor_user_id, recipient_user_id, amount_cents, tier,
                                   pin_duration_secs, status, idempotency_key)
         VALUES ('s', $1, '@x:hs', 500, 'blue', 0, 'succeeded', 'closed-' || $1)",
        "INSERT INTO mm_ad_impressions (id, impression_token, ad_id, stream_id, viewer_user_id, slot, owner_type)
         VALUES ('i' || $1, 't' || $1, 'ad-closed-test', 's', $1, 'pre', 'platform')",
        "INSERT INTO mm_room_stream_hosts (matrix_room_id, mode, allowed_user_ids)
         VALUES ('!h:' || $1, 'restricted', ARRAY[$1, '@x:hs'])",
    ] {
        sqlx::query(sql).bind(who).execute(&s.pool).await.expect(sql);
    }
    let (_, room) = s.room().await;
    let watched = s.stream(room, "@x:hs", None).await;
    watches(s, who, &watched.id).await;
    is_over(s, &watched.id).await;
    const PERSONAL: [&str; 14] = [
        WATCHED,
        "SELECT count(*) FROM mm_ad_impressions WHERE viewer_user_id = $1",
        "SELECT count(*) FROM mm_creator_follows WHERE user_id = $1",
        "SELECT count(*) FROM mm_follow_rooms WHERE follower_user_id = $1",
        "SELECT count(*) FROM mm_creator_defaults WHERE creator_user_id = $1",
        "SELECT count(*) FROM mm_web_pages WHERE user_id = $1",
        "SELECT count(*) FROM mm_creator_pages WHERE user_id = $1",
        "SELECT count(*) FROM mm_tier_requests WHERE creator_user_id = $1",
        "SELECT count(*) FROM mm_tier_requests WHERE subscriber_user_id = $1",
        "SELECT count(*) FROM mm_creator_blocks WHERE creator_user_id = $1",
        "SELECT count(*) FROM mm_account_rooms WHERE user_id = $1",
        "SELECT count(*) FROM mm_ingest_recording WHERE creator_user_id = $1",
        "SELECT count(*) FROM mm_tvs WHERE user_id = $1",
        "SELECT count(*) FROM mm_room_stream_hosts WHERE $1 = ANY(allowed_user_ids)",
    ];
    says(s, who, true);

    check_only(s, &[who]).await;
    for sql in PERSONAL {
        assert_eq!(rows(s, sql, who).await, 1, "too early: {sql}");
    }

    hours_pass(s, who, 25).await;
    assert!(check_only(s, &[who]).await.complete);
    for sql in PERSONAL {
        assert_eq!(rows(s, sql, who).await, 0, "{sql}");
    }
    let name_and_wallet: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT display_name, lightning_address, stripe_account_id FROM mm_creator_profiles WHERE user_id = $1",
    )
    .bind(who)
    .fetch_one(&s.pool)
    .await
    .expect("the profile stays: Stripe's events name its account");
    assert_eq!(name_and_wallet, (who.clone(), None, Some(creator.account.clone())));
    for (sql, stays) in [
        ("SELECT count(*) FROM mm_donations WHERE donor_user_id = $1", "a payment"),
        ("SELECT count(*) FROM mm_subscriptions WHERE creator_user_id = $1", "a subscription"),
        ("SELECT count(*) FROM mm_creator_blocks WHERE blocked_user_id = $1", "somebody else's block"),
        ("SELECT count(*) FROM mm_user_moderation WHERE user_id = $1 AND suspended", "the mark"),
    ] {
        assert_eq!(rows(s, sql, who).await, 1, "{stays} stays");
    }
    for (sql, counted) in [
        ("SELECT count(*) FROM mm_participants WHERE id = 'p' || $1", "a view"),
        ("SELECT count(*) FROM mm_ad_impressions WHERE id = 'i' || $1", "an ad that was shown"),
    ] {
        assert_eq!(rows(s, sql, who).await, 1, "{counted} still counts, without a name");
    }
    assert_eq!(shop.state(sub.id).await, ends_with_the_paid_period());
    assert!(shop.bot.told(&fan)[0].starts_with("Ada's account"), "told before the name went");
}

/// `who` has a seat in the broadcast. Most seats are never given back: when a broadcast ends,
/// nobody writes down when each of its viewers left.
async fn watches(s: &ApiServer, who: &str, stream_id: &str) {
    sqlx::query("INSERT INTO mm_participants (id, stream_id, user_id) VALUES ('p' || $1, $2, $1)")
        .bind(who)
        .bind(stream_id)
        .execute(&s.pool)
        .await
        .expect("a seat");
}

async fn is_over(s: &ApiServer, stream_id: &str) {
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(stream_id)
        .execute(&s.pool)
        .await
        .expect("end the broadcast");
}

const WATCHED: &str = "SELECT count(*) FROM mm_participants WHERE user_id = $1";

/// Some broadcasts run for days. While one does, the name says who still has to be cut off.
#[tokio::test]
async fn the_name_on_a_running_broadcast_goes_when_it_is_over() {
    let s = server!();
    let who = follower(&s).await;
    let (_, room) = s.room().await;
    let runs = s.stream(room, "@x:hs", None).await;
    watches(&s, &who, &runs.id).await;
    says(&s, &who, true);
    check_only(&s, &[&who]).await;
    hours_pass(&s, &who, 25).await;

    assert!(check_only(&s, &[&who]).await.complete, "there is nothing to do yet");
    assert_eq!(rows(&s, WATCHED, &who).await, 1);

    is_over(&s, &runs.id).await;
    assert!(check_only(&s, &[&who]).await.complete);
    assert_eq!(rows(&s, WATCHED, &who).await, 0);
    let counted = "SELECT count(*) FROM mm_participants WHERE id = 'p' || $1";
    assert_eq!(rows(&s, counted, &who).await, 1, "it still counts, without a name");
}

/// Their data went once. What they watch after that is theirs, until they have been gone for a day again.
#[tokio::test]
async fn an_account_that_is_open_again_keeps_its_name() {
    let s = server!();
    let who = follower(&s).await;
    says(&s, &who, true);
    check_only(&s, &[&who]).await;
    hours_pass(&s, &who, 25).await;
    assert!(check_only(&s, &[&who]).await.complete);
    const FOLLOWS: &str = "SELECT count(*) FROM mm_creator_follows WHERE user_id = $1";
    assert_eq!(rows(&s, FOLLOWS, &who).await, 0, "their data went");
    says(&s, &who, false);
    assert_eq!(check_only(&s, &[&who]).await.reopened, [who.clone()]);

    sqlx::query("INSERT INTO mm_creator_follows (user_id, creator_user_id) VALUES ($1, '@x:hs')")
        .bind(&who)
        .execute(&s.pool)
        .await
        .expect("they follow somebody again");
    let (_, room) = s.room().await;
    let later = s.stream(room, "@x:hs", None).await;
    watches(&s, &who, &later.id).await;
    is_over(&s, &later.id).await;
    assert!(check_only(&s, &[&who]).await.complete);
    assert_eq!(rows(&s, WATCHED, &who).await, 1);

    // Closed a second time: the day begins anew.
    says(&s, &who, true);
    check_only(&s, &[&who]).await;
    assert_eq!(rows(&s, WATCHED, &who).await, 1, "too early");
}

/// While the subscribers of an account are told, it can be opened again.
#[tokio::test]
async fn it_asks_again_before_the_data_goes_when_telling_took_its_time() {
    let shop = shop!();
    let (s, creator) = (&shop.s, shop.creator().await);
    shop.sub(&user("fan"), &creator, "active", 20).await;
    says(s, &creator.id, true);
    check_only(s, &[&creator.id]).await;
    hours_pass(s, &creator.id, 25).await;
    let (homeserver, path) = (s.homeserver.clone(), account_path(&creator.id));
    *shop.bot.then.lock().unwrap() = Some(Box::new(move || {
        homeserver.answer_get(&path, StatusCode::OK, json!({ "deactivated": false }));
    }));

    check_only(s, &[&creator.id]).await;

    let named = "SELECT count(*) FROM mm_creator_profiles WHERE user_id = $1 AND display_name = 'Ada'";
    assert_eq!(rows(s, named, &creator.id).await, 1);
}

/// Between the look at everybody and the turn of one account time passes.
#[tokio::test]
async fn it_asks_again_right_before_what_cannot_be_undone() {
    let shop = shop!();
    let s = &shop.s;
    let (first, fan) = (shop.creator().await, user("fan"));
    shop.sub(&fan, &first, "active", 20).await;
    // Accounts are taken in the order of their names.
    let second = user("zz-last");
    sqlx::query("INSERT INTO mm_creator_follows (user_id, creator_user_id) VALUES ($1, '@x:hs')")
        .bind(&second)
        .execute(&s.pool)
        .await
        .unwrap();
    says(s, &first.id, true);
    says(s, &second, true);
    check_only(s, &[&first.id, &second]).await;
    hours_pass(s, &first.id, 25).await;
    hours_pass(s, &second, 25).await;
    // The second one is opened again while the first one's subscriber is told.
    let (homeserver, path) = (s.homeserver.clone(), account_path(&second));
    *shop.bot.then.lock().unwrap() = Some(Box::new(move || {
        homeserver.answer_get(&path, StatusCode::OK, json!({ "deactivated": false }));
    }));

    check_only(s, &[&first.id, &second]).await;

    assert_eq!(shop.bot.told(&fan).len(), 1);
    let follows = "SELECT count(*) FROM mm_creator_follows WHERE user_id = $1";
    assert_eq!(rows(s, follows, &second).await, 1, "their data is still there");
}
