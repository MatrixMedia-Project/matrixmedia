//! PG-gated coverage for the prepaid wallet schema (WS-D, design §17.5).
//!
//! These test **money**, so the bar is different from the rest of the suite: every
//! invariant here is one the application must be unable to violate even by mistake,
//! because the failure is either unbilled revenue or a customer charged twice
//! (§17.2). Where an invariant can be pushed into the database it has been, and
//! these assert that it really is enforced there rather than by convention.

use std::sync::OnceLock;

use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_db::test_support::require_or_try_pool as try_pool;

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| Mutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}

fn wallet_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// The ledger is append-only, so a test fixture has to use the same documented
/// maintenance door a retention job would — which is a small proof that the door
/// works and that nothing else can open it.
async fn wipe(pool: &PgPool) {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .expect("open the maintenance door");
    for t in [
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.expect("commit wipe");
}

async fn new_wallet(pool: &PgPool, user: &str, currency: &str, credit_limit: i64) {
    sqlx::query(
        "INSERT INTO mm_broadcaster_wallet (user_id, currency, credit_limit_minor)
         VALUES ($1, $2, $3)",
    )
    .bind(user)
    .bind(currency)
    .bind(credit_limit)
    .execute(pool)
    .await
    .expect("create wallet");
}

async fn tx(
    pool: &PgPool,
    user: &str,
    currency: &str,
    kind: &str,
    amount: i64,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mm_wallet_transactions
             (user_id, currency, kind, amount_minor, idempotency_key)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(user)
    .bind(currency)
    .bind(kind)
    .bind(amount)
    .bind(key)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn balance(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar("SELECT balance_minor FROM mm_broadcaster_wallet WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("read balance")
}

async fn ledger_sum(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_minor), 0)::BIGINT FROM mm_wallet_transactions WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .expect("sum ledger")
}

macro_rules! pg_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!(concat!("MM_DATABASE_URL not set — skipping ", stringify!($name)));
                return;
            };
            let _guard = wallet_lock().lock().await;
            ensure_migrations(&$pool).await;
            wipe(&$pool).await;
            $body
        }
    };
}

// ── The invariant everything else rests on ───────────────────────────────────

// THE ONE THAT MATTERS. The balance is not a cached number that application code
// keeps in step — it is maintained by the database in the same statement as the
// transaction, so it cannot drift from the ledger no matter what the application
// does or fails to do.
pg_test!(the_balance_is_always_the_sum_of_the_ledger, pool, {
    new_wallet(&pool, "@a:hs", "eur", 0).await;

    tx(&pool, "@a:hs", "eur", "deposit", 10_000, "d1").await.expect("deposit");
    assert_eq!(balance(&pool, "@a:hs").await, 10_000);

    tx(&pool, "@a:hs", "eur", "charge", -2_500, "c1").await.expect("charge");
    tx(&pool, "@a:hs", "eur", "charge", -1_000, "c2").await.expect("charge");
    tx(&pool, "@a:hs", "eur", "refund", 500, "r1").await.expect("refund");

    assert_eq!(balance(&pool, "@a:hs").await, 7_000);
    assert_eq!(
        balance(&pool, "@a:hs").await,
        ledger_sum(&pool, "@a:hs").await,
        "the balance and the ledger disagree — one of them is a lie about someone's money"
    );
});

// The overdraft limit is a CHECK on the wallet, and the trigger applies the
// transaction in the same statement — so a charge past the limit fails the INSERT
// and leaves the balance untouched. "Cannot spend past the limit" is a database
// guarantee, not a check in a code path somebody could bypass.
pg_test!(a_charge_past_the_credit_limit_fails_and_changes_nothing, pool, {
    new_wallet(&pool, "@b:hs", "eur", 0).await;
    tx(&pool, "@b:hs", "eur", "deposit", 1_000, "d1").await.expect("deposit");

    let err = tx(&pool, "@b:hs", "eur", "charge", -1_001, "c1")
        .await
        .expect_err("spending past a zero credit limit must fail");
    assert!(
        format!("{err}").contains("wallet_within_credit_limit"),
        "expected the credit-limit constraint to refuse it, got: {err}"
    );

    assert_eq!(balance(&pool, "@b:hs").await, 1_000, "the balance must be untouched");
    assert_eq!(ledger_sum(&pool, "@b:hs").await, 1_000, "and no ledger row written");
});

// A non-zero credit limit is a per-broadcaster commercial decision, and it must
// actually permit the overdraft it names — to exactly that point and no further.
pg_test!(a_credit_limit_permits_exactly_that_much_overdraft, pool, {
    new_wallet(&pool, "@c:hs", "eur", 500).await;

    tx(&pool, "@c:hs", "eur", "charge", -500, "c1")
        .await
        .expect("down to -500 is within a 500 limit");
    assert_eq!(balance(&pool, "@c:hs").await, -500);

    tx(&pool, "@c:hs", "eur", "charge", -1, "c2")
        .await
        .expect_err("one minor unit past the limit must fail");
    assert_eq!(balance(&pool, "@c:hs").await, -500);
});

// ── Idempotency: the difference between a retry and a double charge ───────────

// §17.2: a double-counted usage event is an angry customer. The idempotency key is
// a uniqueness constraint rather than a de-duplication pass, so a retried charge
// cannot succeed twice even if two workers race.
pg_test!(the_same_idempotency_key_cannot_charge_twice, pool, {
    new_wallet(&pool, "@d:hs", "eur", 0).await;
    tx(&pool, "@d:hs", "eur", "deposit", 10_000, "d1").await.expect("deposit");

    tx(&pool, "@d:hs", "eur", "charge", -1_000, "same-key").await.expect("first");
    let err = tx(&pool, "@d:hs", "eur", "charge", -1_000, "same-key")
        .await
        .expect_err("a replay must be refused");
    assert!(
        format!("{err}").contains("wallet_tx_idempotency_unique"),
        "got: {err}"
    );
    assert_eq!(
        balance(&pool, "@d:hs").await,
        9_000,
        "the retry must not have moved the balance a second time"
    );
});

// ── Structural correctness the application cannot get wrong ──────────────────

// Without this, a "charge" could credit the wallet — a sign error that reads as a
// gift and bills as nothing.
pg_test!(a_charge_must_be_negative_and_a_deposit_positive, pool, {
    new_wallet(&pool, "@e:hs", "eur", 0).await;

    assert!(
        tx(&pool, "@e:hs", "eur", "charge", 1_000, "wrong-sign-charge").await.is_err(),
        "a positive charge would credit the wallet"
    );
    assert!(
        tx(&pool, "@e:hs", "eur", "deposit", -1_000, "wrong-sign-deposit").await.is_err(),
        "a negative deposit would silently bill a customer for paying us"
    );
    // An adjustment may go either way — that is what makes it an adjustment — but
    // it may not be zero, which would be a ledger row that means nothing.
    //
    // A balance first: a negative adjustment against zero with a zero credit limit
    // is correctly refused by the overdraft constraint, which is what the first
    // draft of this test got wrong.
    tx(&pool, "@e:hs", "eur", "deposit", 1_000, "e-deposit").await.expect("deposit");
    tx(&pool, "@e:hs", "eur", "adjustment", -5, "adj-neg").await.expect("negative adjustment");
    tx(&pool, "@e:hs", "eur", "adjustment", 5, "adj-pos").await.expect("positive adjustment");
    assert!(
        tx(&pool, "@e:hs", "eur", "adjustment", 0, "adj-zero").await.is_err(),
        "a zero-value ledger row records nothing and hides the fact that nothing happened"
    );
});

// A EUR charge must not land on a USD wallet. Enforced by a composite foreign key
// rather than a comparison, because a comparison is something a new code path can
// forget and a foreign key is not.
pg_test!(a_transaction_cannot_be_in_a_different_currency_than_its_wallet, pool, {
    new_wallet(&pool, "@f:hs", "eur", 0).await;
    tx(&pool, "@f:hs", "eur", "deposit", 10_000, "d1").await.expect("deposit");

    let err = tx(&pool, "@f:hs", "usd", "charge", -1_000, "x-currency")
        .await
        .expect_err("cross-currency must be structurally impossible");
    assert!(
        format!("{err}").contains("wallet_tx_currency_matches_wallet"),
        "expected the composite FK to refuse it, got: {err}"
    );
});

// A ledger you can edit is not a ledger. Corrections are compensating entries, so
// the audit trail shows what happened AND what was done about it.
pg_test!(the_ledger_is_append_only, pool, {
    new_wallet(&pool, "@g:hs", "eur", 0).await;
    tx(&pool, "@g:hs", "eur", "deposit", 10_000, "d1").await.expect("deposit");

    let upd = sqlx::query("UPDATE mm_wallet_transactions SET amount_minor = 1 WHERE user_id = $1")
        .bind("@g:hs")
        .execute(&pool)
        .await;
    assert!(upd.is_err(), "editing a ledger row must raise");

    let del = sqlx::query("DELETE FROM mm_wallet_transactions WHERE user_id = $1")
        .bind("@g:hs")
        .execute(&pool)
        .await;
    assert!(del.is_err(), "deleting a ledger row must raise");

    assert_eq!(balance(&pool, "@g:hs").await, 10_000, "and nothing changed");
});

pg_test!(a_transaction_for_a_nonexistent_wallet_is_refused, pool, {
    // The FK catches it before the trigger does, but either way: no wallet, no
    // money movement, and no orphaned ledger row to reconcile later.
    assert!(
        tx(&pool, "@nobody:hs", "eur", "deposit", 100, "orphan").await.is_err(),
        "a ledger row with no wallet is money that belongs to no one"
    );
});

pg_test!(a_currency_must_be_three_lowercase_letters, pool, {
    for bad in ["EUR", "eu", "euro", "e1r", ""] {
        let r = sqlx::query(
            "INSERT INTO mm_broadcaster_wallet (user_id, currency) VALUES ($1, $2)",
        )
        .bind(format!("@cur-{bad}:hs"))
        .bind(bad)
        .execute(&pool)
        .await;
        assert!(r.is_err(), "currency {bad:?} must be refused");
    }
    new_wallet(&pool, "@ok:hs", "jpy", 0).await;
});

// ── Usage events and rating ──────────────────────────────────────────────────

async fn usage(
    pool: &PgPool,
    user: &str,
    broadcast: &str,
    unit: &str,
    qty_milli: i64,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mm_usage_events
             (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
         VALUES ($1, $2, $3, $4, $5, now())",
    )
    .bind(user)
    .bind(broadcast)
    .bind(unit)
    .bind(qty_milli)
    .bind(key)
    .execute(pool)
    .await
    .map(|_| ())
}

// A lost event is unbilled revenue; a duplicate is an angry customer. The key is
// unique, so the metering side can retry freely — which it must, because §17.5
// requires events to survive node loss by buffering and re-sending.
pg_test!(a_usage_event_cannot_be_recorded_twice, pool, {
    new_wallet(&pool, "@h:hs", "eur", 0).await;
    usage(&pool, "@h:hs", "b1", "egress_gb", 1_234, "node1-b1-egress-0001")
        .await
        .expect("first");
    let err = usage(&pool, "@h:hs", "b1", "egress_gb", 1_234, "node1-b1-egress-0001")
        .await
        .expect_err("a replayed event must be refused");
    assert!(format!("{err}").contains("usage_idempotency_unique"), "got: {err}");
});

// Rating is all-or-nothing. A half-rated row would either bill twice or never
// bill, depending on which half the rater happened to trust.
pg_test!(a_usage_event_cannot_be_half_rated, pool, {
    new_wallet(&pool, "@i:hs", "eur", 0).await;
    usage(&pool, "@i:hs", "b1", "gpu_minute", 30_000, "u1").await.expect("event");

    let half = sqlx::query(
        "UPDATE mm_usage_events SET rated_at = now() WHERE idempotency_key = 'u1'",
    )
    .execute(&pool)
    .await;
    assert!(
        half.is_err(),
        "marking an event rated without recording WHICH rate card rated it makes the \
         charge unexplainable and unreproducible"
    );
});

// §17.5: historical usage is never re-rated against a new card, so a rated event
// records the version that rated it.
pg_test!(a_rated_event_records_the_rate_card_version_that_rated_it, pool, {
    new_wallet(&pool, "@j:hs", "eur", 0).await;
    tx(&pool, "@j:hs", "eur", "deposit", 100_000, "d1").await.expect("deposit");
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor)
         VALUES (1, 'eur', 'egress_gb', 9)",
    )
    .execute(&pool)
    .await
    .expect("rate card");
    usage(&pool, "@j:hs", "b1", "egress_gb", 2_000, "u1").await.expect("event");

    // 2.000 GB at 9 minor units per GB = 18.
    tx(&pool, "@j:hs", "eur", "charge", -18, "rate-u1").await.expect("charge");
    let txid: i64 = sqlx::query_scalar(
        "SELECT id FROM mm_wallet_transactions WHERE idempotency_key = 'rate-u1'",
    )
    .fetch_one(&pool)
    .await
    .expect("tx id");

    sqlx::query(
        "UPDATE mm_usage_events
            SET rated_at = now(), rate_card_version = 1, transaction_id = $1
          WHERE idempotency_key = 'u1'",
    )
    .bind(txid)
    .execute(&pool)
    .await
    .expect("a complete rating must be allowed");

    let (ver, tid): (Option<i32>, Option<i64>) = sqlx::query_as(
        "SELECT rate_card_version, transaction_id FROM mm_usage_events WHERE idempotency_key = 'u1'",
    )
    .fetch_one(&pool)
    .await
    .expect("read back");
    assert_eq!(ver, Some(1));
    assert_eq!(tid, Some(txid), "the charge must be traceable from the event");
});

// The rating queue. A partial index on `rated_at IS NULL` is the work list, and it
// must actually shrink as work is done or the rater re-reads the whole history
// every tick.
pg_test!(the_unrated_queue_shrinks_as_events_are_rated, pool, {
    new_wallet(&pool, "@k:hs", "eur", 0).await;
    for i in 0..3 {
        usage(&pool, "@k:hs", "b1", "node_minute", 60_000, &format!("u{i}"))
            .await
            .expect("event");
    }
    let unrated = |p: PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM mm_usage_events WHERE rated_at IS NULL",
        )
        .fetch_one(&p)
        .await
        .expect("count")
    };
    assert_eq!(unrated(pool.clone()).await, 3);

    sqlx::query(
        "UPDATE mm_usage_events SET rated_at = now(), rate_card_version = 1
          WHERE idempotency_key = 'u0'",
    )
    .execute(&pool)
    .await
    .expect("rate one");
    assert_eq!(unrated(pool.clone()).await, 2);
});

// Tier-1 shared infrastructure is deliberately not a billable unit (§17.2): it is
// not cleanly attributable to one broadcast, so it goes into a flat fee or into
// margin, never a line item a customer could dispute.
pg_test!(shared_infrastructure_is_not_a_billable_unit, pool, {
    new_wallet(&pool, "@l:hs", "eur", 0).await;
    assert!(
        usage(&pool, "@l:hs", "b1", "tier1_share", 1, "u1").await.is_err(),
        "adding a unit for shared infrastructure would put an unattributable, \
         disputable line item on a customer's invoice"
    );
});

// ── The store over the schema (wallet_db.rs) ─────────────────────────────────

use mm_db::wallet_db::{treat_replay_as_success, ChargeOutcome, PgWalletDb, WalletError};

// A replayed charge is a SUCCESS, not a failure. This is the one thing the store
// adds over the schema, and it matters: a biller that treats its own retry as an
// error either stops retrying — losing revenue — or charges twice.
pg_test!(a_replayed_charge_reports_success_not_failure, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@m:hs", "eur", 0).await.expect("wallet");
    db.deposit("@m:hs", "eur", 10_000, "dep-1").await.expect("deposit");

    let first = db.charge("@m:hs", "eur", 1_000, "usage-42", Some("b1")).await;
    assert_eq!(treat_replay_as_success(first).expect("first"), ChargeOutcome::Applied);

    let second = db.charge("@m:hs", "eur", 1_000, "usage-42", Some("b1")).await;
    assert_eq!(
        treat_replay_as_success(second).expect("a replay is success"),
        ChargeOutcome::AlreadyApplied
    );

    assert_eq!(
        db.get("@m:hs").await.expect("get").expect("wallet").balance_minor,
        9_000,
        "the retry must not have moved the balance twice"
    );
});

// Insufficient funds is not an error in the system — it is the answer to "can this
// broadcast afford to continue", and the demotion ladder acts on it. So it has its
// own variant rather than arriving as an opaque database string.
pg_test!(insufficient_funds_is_a_distinct_actionable_outcome, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@n:hs", "eur", 0).await.expect("wallet");
    db.deposit("@n:hs", "eur", 500, "dep-1").await.expect("deposit");

    let err = db
        .charge("@n:hs", "eur", 501, "too-much", None)
        .await
        .expect_err("must refuse");
    assert!(
        matches!(err, WalletError::InsufficientFunds { .. }),
        "the ladder needs to tell 'no money' from 'database down', got: {err}"
    );
});

// `spendable_minor`, not `balance_minor`, is what the gate and the ladder compare
// against: a wallet at zero with a credit limit can still pay.
pg_test!(spendable_accounts_for_the_credit_limit, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@o:hs", "eur", 2_000).await.expect("wallet");
    let w = db.get("@o:hs").await.expect("get").expect("wallet");
    assert_eq!(w.balance_minor, 0);
    assert_eq!(
        w.spendable_minor(),
        2_000,
        "a zero balance with a 2000 credit limit can still pay for 2000"
    );

    db.charge("@o:hs", "eur", 2_000, "c1", None).await.expect("within limit");
    let w = db.get("@o:hs").await.expect("get").expect("wallet");
    assert_eq!(w.balance_minor, -2_000);
    assert_eq!(w.spendable_minor(), 0, "and now it cannot");
});

// A caller passing a negative "charge" is a bug, and letting it through would
// credit the wallet. Refused before the database sees it, so the error names the
// caller's mistake rather than a constraint.
pg_test!(a_negative_charge_is_refused_as_a_caller_bug, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@p:hs", "eur", 0).await.expect("wallet");
    assert!(db.charge("@p:hs", "eur", -100, "neg", None).await.is_err());
    assert!(db.charge("@p:hs", "eur", 0, "zero", None).await.is_err());
});

// A currency mismatch is always a bug — the rate card and the wallet must agree
// before a charge is attempted — so the message names both currencies rather than
// sending someone to the database to find out which is which.
pg_test!(a_currency_mismatch_names_both_currencies, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@q:hs", "eur", 0).await.expect("wallet");
    db.deposit("@q:hs", "eur", 1_000, "dep").await.expect("deposit");

    let err = db
        .charge("@q:hs", "usd", 100, "x", None)
        .await
        .expect_err("cross-currency must fail");
    let msg = err.to_string();
    assert!(matches!(err, WalletError::CurrencyMismatch { .. }), "got {msg}");
    assert!(msg.contains("usd") && msg.contains("eur"), "got {msg}");
});

pg_test!(charging_a_wallet_that_does_not_exist_says_so, pool, {
    let db = PgWalletDb::new(pool.clone());
    let err = db
        .charge("@nobody:hs", "eur", 100, "k", None)
        .await
        .expect_err("must fail");
    assert!(matches!(err, WalletError::NoWallet { .. }), "got {err}");
});

pg_test!(creating_a_wallet_twice_is_idempotent, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@r:hs", "eur", 0).await.expect("first");
    db.deposit("@r:hs", "eur", 5_000, "dep").await.expect("deposit");
    // A second create must not reset the balance — an ON CONFLICT DO UPDATE here
    // would silently zero a wallet on a retried signup.
    db.create_wallet("@r:hs", "eur", 999).await.expect("second");
    let w = db.get("@r:hs").await.expect("get").expect("wallet");
    assert_eq!(w.balance_minor, 5_000, "a repeated create must not touch the money");
    assert_eq!(w.credit_limit_minor, 0, "nor silently change the credit limit");
});

// ── Operator entries, the keep-active flag and the allowance (V067) ──────────

use mm_db::wallet_db::OperatorEntry;

async fn ledger_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_wallet_transactions WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .expect("count ledger rows")
}

// An operator's deposit opens the account if there is none, and the ledger says
// who put the money in and why. Replaying the same key is a success that moves
// nothing, exactly like a replayed charge.
pg_test!(an_operator_deposit_records_who_and_why, pool, {
    let db = PgWalletDb::new(pool.clone());
    assert!(db.get("@alice:example.org").await.expect("get").is_none(), "no account yet");

    let first = db
        .operator_entry(
            "@alice:example.org",
            "eur",
            OperatorEntry::Deposit,
            500,
            "k1",
            "@op:example.org",
            "bank transfer",
        )
        .await
        .expect("first deposit");
    assert_eq!(first, ChargeOutcome::Applied);
    assert_eq!(balance(&pool, "@alice:example.org").await, 500);

    let rows = db.entries("@alice:example.org", 10).await.expect("entries");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, "deposit");
    assert_eq!(rows[0].amount_minor, 500);
    assert_eq!(rows[0].actor.as_deref(), Some("@op:example.org"));
    assert_eq!(rows[0].note.as_deref(), Some("bank transfer"));
    assert_eq!(rows[0].broadcast_id, None);

    let again = db
        .operator_entry(
            "@alice:example.org",
            "eur",
            OperatorEntry::Deposit,
            500,
            "k1",
            "@op:example.org",
            "bank transfer",
        )
        .await
        .expect("a replay is success");
    assert_eq!(again, ChargeOutcome::AlreadyApplied);
    assert_eq!(balance(&pool, "@alice:example.org").await, 500, "the replay moved nothing");
    assert_eq!(ledger_rows(&pool, "@alice:example.org").await, 1, "and wrote no second row");
});

// A correction downwards may not take the ledger below zero: the existing
// overdraft CHECK refuses it, and the caller hears "insufficient funds".
pg_test!(a_negative_adjustment_cannot_take_the_ledger_below_zero, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.operator_entry(
        "@bob:example.org",
        "eur",
        OperatorEntry::Deposit,
        100,
        "dep-bob",
        "@op:example.org",
        "opening balance",
    )
    .await
    .expect("deposit");
    assert_eq!(balance(&pool, "@bob:example.org").await, 100);

    let err = db
        .operator_entry(
            "@bob:example.org",
            "eur",
            OperatorEntry::Adjustment,
            -150,
            "adj-bob",
            "@op:example.org",
            "correction",
        )
        .await
        .expect_err("past zero must be refused");
    assert!(
        matches!(err, WalletError::InsufficientFunds { requested_minor: -150, .. }),
        "got {err}"
    );
    assert_eq!(balance(&pool, "@bob:example.org").await, 100, "the balance is untouched");
    assert_eq!(ledger_rows(&pool, "@bob:example.org").await, 1, "and no row was written");
});

// Both are operator decisions per account: a new account has the flag off and the
// allowance unset (NULL = the server-wide setting) until someone sets them.
pg_test!(the_flag_is_off_and_the_allowance_unset_until_an_operator_sets_them, pool, {
    let db = PgWalletDb::new(pool.clone());
    db.create_wallet("@carol:example.org", "eur", 0).await.expect("wallet");
    let w = db.get("@carol:example.org").await.expect("get").expect("wallet");
    assert!(!w.keep_active);
    assert_eq!(w.minus_allowance_minor, None);

    assert!(db.set_keep_active("@carol:example.org", true).await.expect("set flag"));
    let w = db.get("@carol:example.org").await.expect("get").expect("wallet");
    assert!(w.keep_active);

    assert!(db
        .set_minus_allowance("@carol:example.org", Some(300))
        .await
        .expect("set allowance"));
    let w = db.get("@carol:example.org").await.expect("get").expect("wallet");
    assert_eq!(w.minus_allowance_minor, Some(300));

    assert!(db
        .set_minus_allowance("@carol:example.org", None)
        .await
        .expect("unset allowance"));
    let w = db.get("@carol:example.org").await.expect("get").expect("wallet");
    assert_eq!(w.minus_allowance_minor, None);

    assert!(
        db.set_minus_allowance("@carol:example.org", Some(-1)).await.is_err(),
        "a negative allowance is refused by the schema"
    );
    let w = db.get("@carol:example.org").await.expect("get").expect("wallet");
    assert_eq!(w.minus_allowance_minor, None, "and the refused value was not stored");

    assert!(
        !db.set_keep_active("@nobody:example.org", true).await.expect("no error"),
        "no account means false, not an error"
    );
    assert!(
        !db.set_minus_allowance("@nobody:example.org", Some(1)).await.expect("no error"),
        "no account means false, not an error"
    );
});

// A deposit that is not positive and an adjustment of zero are caller bugs,
// refused before the database is touched: not even the account is created.
pg_test!(a_meaningless_operator_entry_is_refused_before_the_database, pool, {
    let db = PgWalletDb::new(pool.clone());
    for (kind, amount) in [
        (OperatorEntry::Deposit, 0),
        (OperatorEntry::Deposit, -5),
        (OperatorEntry::Adjustment, 0),
    ] {
        assert!(
            db.operator_entry(
                "@dave:example.org",
                "eur",
                kind,
                amount,
                "bad",
                "@op:example.org",
                "x",
            )
            .await
            .is_err(),
            "{kind:?} of {amount} must be refused"
        );
    }
    assert!(
        db.get("@dave:example.org").await.expect("get").is_none(),
        "a refused entry must not have opened an account"
    );
});

// `list` is ordered by user id; `entries` is newest first.
pg_test!(accounts_list_by_user_and_entries_newest_first, pool, {
    let db = PgWalletDb::new(pool.clone());
    for user in ["@zed:example.org", "@amy:example.org", "@mia:example.org"] {
        db.create_wallet(user, "eur", 0).await.expect("wallet");
    }
    let users: Vec<String> = db
        .list(10)
        .await
        .expect("list")
        .into_iter()
        .map(|w| w.user_id)
        .collect();
    assert_eq!(
        users,
        ["@amy:example.org", "@mia:example.org", "@zed:example.org"]
    );
    assert_eq!(db.list(2).await.expect("list").len(), 2, "the limit is honoured");

    let op = |kind, amount, key, note| {
        db.operator_entry("@amy:example.org", "eur", kind, amount, key, "@op:example.org", note)
    };
    op(OperatorEntry::Deposit, 100, "e1", "first").await.expect("e1");
    op(OperatorEntry::Adjustment, -40, "e2", "second").await.expect("e2");
    db.charge("@amy:example.org", "eur", 10, "e3", Some("b1"))
        .await
        .expect("e3");

    let rows = db.entries("@amy:example.org", 10).await.expect("entries");
    let kinds: Vec<(&str, i64)> = rows
        .iter()
        .map(|r| (r.kind.as_str(), r.amount_minor))
        .collect();
    assert_eq!(
        kinds,
        [("charge", -10), ("adjustment", -40), ("deposit", 100)]
    );
    assert_eq!(rows[0].actor, None, "a charge has no operator");
    assert_eq!(rows[0].broadcast_id.as_deref(), Some("b1"));
    let newest = db.entries("@amy:example.org", 1).await.expect("entries");
    assert_eq!(newest.len(), 1, "the limit is honoured");
    assert_eq!(newest[0].kind, "charge");
    assert_eq!(balance(&pool, "@amy:example.org").await, 50);
});

// The row stored under an idempotency key, with the account it belongs to: how a
// caller tells its own replay from a key reused for a different entry, since the
// key is unique across all accounts.
pg_test!(the_entry_stored_under_a_key_can_be_read_back, pool, {
    let db = PgWalletDb::new(pool.clone());
    assert!(
        db.entry_by_key("admin:nothing-here").await.expect("read").is_none(),
        "an unused key has no entry"
    );
    db.operator_entry(
        "@erin:example.org",
        "eur",
        OperatorEntry::Deposit,
        700,
        "admin:k-erin",
        "@op:example.org",
        "bank transfer",
    )
    .await
    .expect("deposit");
    db.charge("@erin:example.org", "eur", 20, "charge:k-erin", Some("b9"))
        .await
        .expect("charge");

    let (user, entry) = db
        .entry_by_key("admin:k-erin")
        .await
        .expect("read")
        .expect("the deposit is found by its key");
    assert_eq!(user, "@erin:example.org");
    assert_eq!(entry.kind, "deposit");
    assert_eq!(entry.amount_minor, 700);
    assert_eq!(entry.note.as_deref(), Some("bank transfer"));
    assert_eq!(entry.actor.as_deref(), Some("@op:example.org"));
    assert_eq!(entry.broadcast_id, None);

    let (_, charge) = db
        .entry_by_key("charge:k-erin")
        .await
        .expect("read")
        .expect("the charge is found by its key");
    assert_eq!(charge.kind, "charge");
    assert_eq!(charge.amount_minor, -20);
    assert_eq!(charge.broadcast_id.as_deref(), Some("b9"));
});

// The account is opened and the entry written in one transaction: an entry the
// schema refuses takes the account it would have opened with it, because an
// account row is what makes a streamer's usage billable.
pg_test!(a_refused_first_entry_leaves_no_account, pool, {
    let db = PgWalletDb::new(pool.clone());
    let err = db
        .operator_entry(
            "@fay:example.org",
            "eur",
            OperatorEntry::Adjustment,
            -150,
            "admin:k-fay",
            "@op:example.org",
            "correction",
        )
        .await
        .expect_err("a first entry below zero must be refused");
    assert!(
        matches!(err, WalletError::InsufficientFunds { requested_minor: -150, .. }),
        "got {err}"
    );
    assert!(
        db.get("@fay:example.org").await.expect("get").is_none(),
        "the refused entry left no account behind"
    );
    assert_eq!(ledger_rows(&pool, "@fay:example.org").await, 0);
});

// A replay inside the transaction is still a success that moves nothing, and the
// account the first entry opened stays.
pg_test!(a_replayed_entry_is_still_a_success_inside_the_transaction, pool, {
    let db = PgWalletDb::new(pool.clone());
    let entry = || {
        db.operator_entry(
            "@gus:example.org",
            "eur",
            OperatorEntry::Deposit,
            400,
            "admin:k-gus",
            "@op:example.org",
            "bank transfer",
        )
    };
    assert_eq!(entry().await.expect("first"), ChargeOutcome::Applied);
    assert_eq!(entry().await.expect("replay"), ChargeOutcome::AlreadyApplied);
    assert_eq!(balance(&pool, "@gus:example.org").await, 400, "the money moved once");
    assert_eq!(ledger_rows(&pool, "@gus:example.org").await, 1);
    let w = db.get("@gus:example.org").await.expect("get").expect("the account exists");
    assert_eq!(w.currency, "eur");
});

// An entry in a currency the account does not hold is refused, and the account
// is exactly as it was.
pg_test!(an_entry_in_another_currency_leaves_the_account_as_it_was, pool, {
    let db = PgWalletDb::new(pool.clone());
    new_wallet(&pool, "@hal:example.org", "usd", 0).await;
    tx(&pool, "@hal:example.org", "usd", "deposit", 900, "hal-d1")
        .await
        .expect("deposit");
    let err = db
        .operator_entry(
            "@hal:example.org",
            "eur",
            OperatorEntry::Deposit,
            100,
            "admin:k-hal",
            "@op:example.org",
            "bank transfer",
        )
        .await
        .expect_err("an eur entry on a usd account must be refused");
    assert!(
        matches!(
            &err,
            WalletError::CurrencyMismatch { wallet, attempted, .. } if wallet == "usd" && attempted == "eur"
        ),
        "got {err}"
    );
    let w = db.get("@hal:example.org").await.expect("get").expect("wallet");
    assert_eq!(w.currency, "usd");
    assert_eq!(w.balance_minor, 900);
    assert_eq!(ledger_rows(&pool, "@hal:example.org").await, 1);
});

// The transaction-capable forms a caller uses to change an account's controls
// together with rows of its own (an audit row): rolled back, nothing stays,
// not even the account they opened; committed, all of it does.
pg_test!(the_account_controls_change_inside_a_callers_transaction, pool, {
    use mm_db::wallet_db::{lock_account, open_account, update_keep_active, update_minus_allowance};
    let db = PgWalletDb::new(pool.clone());

    let mut tx = pool.begin().await.expect("begin");
    assert!(lock_account(&mut *tx, "@ivy:example.org").await.expect("lock").is_none());
    open_account(&mut *tx, "@ivy:example.org", "eur").await.expect("open");
    let w = lock_account(&mut *tx, "@ivy:example.org")
        .await
        .expect("lock")
        .expect("the account is visible inside the transaction");
    assert_eq!((w.currency.as_str(), w.balance_minor, w.keep_active), ("eur", 0, false));
    assert!(update_keep_active(&mut *tx, "@ivy:example.org", true).await.expect("flag"));
    assert!(update_minus_allowance(&mut *tx, "@ivy:example.org", Some(300)).await.expect("allowance"));
    tx.rollback().await.expect("rollback");
    assert!(db.get("@ivy:example.org").await.expect("get").is_none(), "nothing stayed");

    let mut tx = pool.begin().await.expect("begin");
    open_account(&mut *tx, "@ivy:example.org", "eur").await.expect("open");
    assert!(update_keep_active(&mut *tx, "@ivy:example.org", true).await.expect("flag"));
    assert!(update_minus_allowance(&mut *tx, "@ivy:example.org", Some(300)).await.expect("allowance"));
    tx.commit().await.expect("commit");
    let w = db.get("@ivy:example.org").await.expect("get").expect("wallet");
    assert!(w.keep_active);
    assert_eq!(w.minus_allowance_minor, Some(300));

    assert!(
        !update_keep_active(&pool, "@nobody:example.org", true).await.expect("no error"),
        "no account means false, not an error"
    );

    // Each change moves `updated_at`, which the admin view shows.
    let backdate = || {
        sqlx::query(
            "UPDATE mm_broadcaster_wallet SET updated_at = now() - interval '1 day'
              WHERE user_id = '@ivy:example.org'",
        )
        .execute(&pool)
    };
    let fresh = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT updated_at > now() - interval '1 hour' FROM mm_broadcaster_wallet
              WHERE user_id = '@ivy:example.org'",
        )
        .fetch_one(&pool)
    };
    backdate().await.expect("backdate");
    assert!(update_keep_active(&pool, "@ivy:example.org", false).await.expect("flag"));
    let flag_moved = fresh().await.expect("read");
    backdate().await.expect("backdate");
    assert!(update_minus_allowance(&pool, "@ivy:example.org", None).await.expect("allowance"));
    let allowance_moved = fresh().await.expect("read");
    assert_eq!((flag_moved, allowance_moved), (true, true), "updated_at moves with each control");
});
