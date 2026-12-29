//! What a dollar is worth in sats, for Lightning tips.
//!
//! The operator can fix the rate (`monetization.lightning_sats_per_usd`). Otherwise it
//! comes from the public price page of mempool.space, whose price is already the middle of
//! several exchanges. While that page is silent for long there is no rate, and a tip that
//! needs one is refused: money is never asked for on a guess.
//!
//! The page hears nothing about users, creators or tips: each request is the same plain
//! `GET`, whoever is tipping whom.

mod mempool;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use mm_core::config::LIGHTNING_SATS_PER_USD;
use tokio::sync::Mutex;
use tokio::time::{Duration, timeout};

/// The page is asked at most this often, also when it did not answer.
const ASK_EVERY: TimeDelta = TimeDelta::minutes(10);
/// How old a price may be while no newer one can be had.
const USE_FOR: TimeDelta = TimeDelta::hours(2);
/// How long the page has to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// The least an app is told to keep a rate, in seconds.
const MIN_VALID_SECS: i64 = 60;

const SATS_PER_BTC: i64 = 100_000_000;

/// The price of a bitcoin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub usd_cents: i64,
    /// Since when the page has it.
    pub at: DateTime<Utc>,
}

/// A public page that names the price of a bitcoin.
#[async_trait]
pub trait PricePage: Send + Sync {
    async fn price(&self) -> Result<Price, String>;
}

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub sats_per_usd: i64,
    /// Since when the page has this price; for a fixed rate, now.
    pub as_of: DateTime<Utc>,
    /// For how many seconds from now asking again brings nothing newer.
    pub valid_secs: i64,
}

/// The rate of this server. Cheap to clone: all clones share what is known.
#[derive(Clone)]
pub struct LightningRate {
    page: Option<Arc<dyn PricePage>>,
    clock: Clock,
    known: Arc<Mutex<Known>>,
}

#[derive(Default)]
struct Known {
    asked: Option<DateTime<Utc>>,
    /// Sats for a dollar, and since when.
    answer: Option<(i64, DateTime<Utc>)>,
}

impl LightningRate {
    /// Asks mempool.space.
    pub fn from_mempool_space() -> Self {
        Self::new(Some(mempool::page()), Arc::new(Utc::now))
    }

    /// Knows only a fixed rate and never calls another host.
    pub fn without_page() -> Self {
        Self::new(None, Arc::new(Utc::now))
    }

    pub fn new(page: Option<Arc<dyn PricePage>>, clock: Clock) -> Self {
        Self {
            page,
            clock,
            known: Arc::default(),
        }
    }

    /// The rate now, or `None` when it is not known. `fixed` is the operator's setting.
    pub async fn current(&self, fixed: Option<i64>) -> Option<Rate> {
        if let Some(sats_per_usd) = fixed {
            let valid_secs = ASK_EVERY.num_seconds();
            return Some(Rate {
                sats_per_usd,
                as_of: (self.clock)(),
                valid_secs,
            });
        }
        let page = self.page.clone()?;
        // Held while the page is asked: whoever comes meanwhile waits for that answer.
        let mut known = self.known.clone().lock_owned().await;
        let now = (self.clock)();
        if known
            .asked
            .is_none_or(|asked| now < asked || now - asked >= ASK_EVERY)
        {
            // In a task of its own: a caller who hangs up must not end what the others wait for.
            let ask = tokio::spawn(async move {
                known.asked = Some(now);
                match ask(page.as_ref()).await {
                    // Another clock may be ahead of ours: no price is from the future.
                    Ok(price) => {
                        known.answer = Some((sats_per_usd(price.usd_cents), price.at.min(now)));
                    }
                    Err(error) => tracing::warn!(error, "no bitcoin price from mempool.space"),
                }
                known
            });
            known = ask.await.ok()?;
        }
        let (sats_per_usd, as_of) = known.answer?;
        let asked = known.asked?;
        within(as_of, now, USE_FOR).then(|| Rate {
            sats_per_usd,
            as_of,
            valid_secs: (asked + ASK_EVERY - now).num_seconds().max(MIN_VALID_SECS),
        })
    }
}

/// Whether `now` is at most `age` after `then`. A clock that was set back says no.
fn within(then: DateTime<Utc>, now: DateTime<Utc>, age: TimeDelta) -> bool {
    (TimeDelta::zero()..=age).contains(&(now - then))
}

/// What the page says, if it says so in time and a bitcoin can have that price.
async fn ask(page: &dyn PricePage) -> Result<Price, String> {
    let price = timeout(ANSWER_WITHIN, page.price())
        .await
        .map_err(|_| "no answer in time")??;
    let cents = price.usd_cents;
    if cents > 0 && LIGHTNING_SATS_PER_USD.contains(&sats_per_usd(cents)) {
        Ok(price)
    } else {
        Err(format!("{cents} cents are no price of a bitcoin"))
    }
}

/// Whole sats for a dollar, at a price in cents for a bitcoin.
fn sats_per_usd(cents_per_btc: i64) -> i64 {
    (SATS_PER_BTC * 100 + cents_per_btc / 2) / cents_per_btc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::task::JoinSet;

    /// 2,037 sats for a dollar.
    const PRICE: i64 = 4_908_000;

    type Answer = Result<i64, String>;

    /// A clock the test moves.
    #[derive(Clone)]
    struct Hands(Arc<StdMutex<DateTime<Utc>>>);

    impl Hands {
        fn new() -> Self {
            Self(Arc::new(StdMutex::new(
                "2026-12-28T19:50:00Z".parse().unwrap(),
            )))
        }
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
        fn move_by(&self, by: TimeDelta) {
            *self.0.lock().unwrap() += by;
        }
    }

    /// A page that answers what the test last put there, after `delay`, with a price it
    /// has had for `age`.
    struct Page {
        answer: StdMutex<(Answer, TimeDelta)>,
        delay: Duration,
        hands: Hands,
        asked: AtomicUsize,
    }

    impl Page {
        fn slow(hands: &Hands, answer: Answer, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                answer: StdMutex::new((answer, TimeDelta::zero())),
                delay,
                hands: hands.clone(),
                asked: AtomicUsize::new(0),
            })
        }
        fn at(hands: &Hands, cents: i64) -> Arc<Self> {
            Self::slow(hands, Ok(cents), Duration::ZERO)
        }
        fn now_says(&self, answer: Answer) {
            self.now_says_for(answer, TimeDelta::zero());
        }
        fn now_says_for(&self, answer: Answer, age: TimeDelta) {
            *self.answer.lock().unwrap() = (answer, age);
        }
        fn is_down(&self) {
            self.now_says(Err("HTTP 502".into()));
        }
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl PricePage for Page {
        async fn price(&self) -> Result<Price, String> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            let (answer, age) = self.answer.lock().unwrap().clone();
            answer.map(|usd_cents| Price {
                usd_cents,
                at: self.hands.now() - age,
            })
        }
    }

    fn rate_of(page: &Arc<Page>, hands: &Hands) -> LightningRate {
        let hands = hands.clone();
        LightningRate::new(Some(page.clone()), Arc::new(move || hands.now()))
    }

    async fn sats(rate: &LightningRate) -> Option<i64> {
        rate.current(None).await.map(|r| r.sats_per_usd)
    }

    #[tokio::test]
    async fn a_fixed_rate_is_used_and_no_page_is_asked() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        let fixed = Rate {
            sats_per_usd: 1_800,
            as_of: hands.now(),
            valid_secs: 600,
        };
        assert_eq!(
            rate_of(&page, &hands).current(Some(1_800)).await,
            Some(fixed)
        );
        assert_eq!(page.asked(), 0);
        // Without a page it still works, and only then.
        let alone = LightningRate::without_page();
        assert!(alone.current(Some(1_800)).await.is_some());
        assert_eq!(alone.current(None).await, None);
    }

    #[test]
    fn a_dollar_is_counted_in_whole_sats() {
        for (cents, sats) in [
            (PRICE, 2_037),     // 2037.49
            (4_907_000, 2_038), // 2037.90
            (10_000_000, 1_000),
            (6_666_667, 1_500),
            (100_000, 100_000),
        ] {
            assert_eq!(sats_per_usd(cents), sats, "{cents}");
        }
    }

    #[tokio::test]
    async fn a_price_no_bitcoin_has_is_no_answer() {
        let hands = Hands::new();
        for cents in [0, -PRICE, 49_080, i64::MAX] {
            let page = Page::at(&hands, cents);
            assert_eq!(sats(&rate_of(&page, &hands)).await, None, "{cents}");
        }
    }

    #[tokio::test]
    async fn the_page_is_asked_when_needed_and_at_most_every_ten_minutes() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        let rate = rate_of(&page, &hands);
        hands.move_by(TimeDelta::hours(5));
        assert_eq!(page.asked(), 0, "nobody needed it yet");

        let first = hands.now();
        assert_eq!(rate.current(None).await.unwrap().valid_secs, 600);
        page.now_says(Ok(10_000_000));
        hands.move_by(TimeDelta::seconds(400));
        let kept = Rate {
            sats_per_usd: 2_037,
            as_of: first,
            valid_secs: 200,
        };
        assert_eq!(rate.current(None).await, Some(kept));
        hands.move_by(TimeDelta::seconds(199));
        assert_eq!(
            rate.current(None).await.unwrap().valid_secs,
            60,
            "at least a minute"
        );
        assert_eq!(page.asked(), 1);

        hands.move_by(TimeDelta::seconds(1));
        let newer = Rate {
            sats_per_usd: 1_000,
            as_of: hands.now(),
            valid_secs: 600,
        };
        assert_eq!(rate.current(None).await, Some(newer));
        assert_eq!(page.asked(), 2);
    }

    #[tokio::test]
    async fn a_page_that_does_not_answer_is_not_asked_more_often() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        page.is_down();
        let rate = rate_of(&page, &hands);
        assert_eq!(sats(&rate).await, None);
        page.now_says(Ok(PRICE));
        hands.move_by(TimeDelta::seconds(599));
        assert_eq!(sats(&rate).await, None);
        assert_eq!(page.asked(), 1);
        hands.move_by(TimeDelta::seconds(1));
        assert_eq!(sats(&rate).await, Some(2_037));
    }

    #[tokio::test]
    async fn an_old_price_is_used_for_two_hours_and_no_longer() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        let rate = rate_of(&page, &hands);
        let first = hands.now();
        assert_eq!(sats(&rate).await, Some(2_037));
        page.is_down();

        hands.move_by(TimeDelta::hours(2));
        let old = Rate {
            sats_per_usd: 2_037,
            as_of: first,
            valid_secs: 600,
        };
        assert_eq!(rate.current(None).await, Some(old));
        hands.move_by(TimeDelta::seconds(1));
        assert_eq!(rate.current(None).await, None);
    }

    /// The page may answer and still have nothing new: its price ages from when it got it.
    #[tokio::test]
    async fn the_age_of_a_price_is_what_the_page_says() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        let rate = rate_of(&page, &hands);
        page.now_says_for(Ok(PRICE), TimeDelta::minutes(5));
        let as_of = hands.now() - TimeDelta::minutes(5);
        assert_eq!(rate.current(None).await.unwrap().as_of, as_of);

        hands.move_by(TimeDelta::minutes(10));
        page.now_says_for(Ok(PRICE), TimeDelta::minutes(121));
        assert_eq!(rate.current(None).await, None);

        // Its clock is ahead of ours.
        hands.move_by(TimeDelta::minutes(10));
        page.now_says_for(Ok(PRICE), TimeDelta::minutes(-3));
        assert_eq!(rate.current(None).await.unwrap().as_of, hands.now());
    }

    /// A clock that is set back must not make an old price young again.
    #[tokio::test]
    async fn a_clock_that_goes_back_does_not_keep_an_old_rate() {
        let hands = Hands::new();
        let page = Page::at(&hands, PRICE);
        let rate = rate_of(&page, &hands);
        assert_eq!(sats(&rate).await, Some(2_037));
        page.is_down();
        hands.move_by(TimeDelta::hours(-1));
        assert_eq!(sats(&rate).await, None);
        assert_eq!(page.asked(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn many_people_at_once_make_one_question() {
        let hands = Hands::new();
        let page = Page::slow(&hands, Ok(PRICE), Duration::from_secs(2));
        let rate = rate_of(&page, &hands);
        let mut people = JoinSet::new();
        for _ in 0..50 {
            let rate = rate.clone();
            people.spawn(async move { sats(&rate).await });
        }
        assert_eq!(people.join_all().await, vec![Some(2_037); 50]);
        assert_eq!(page.asked(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_waits_long_for_a_page_that_hangs() {
        let hands = Hands::new();
        let page = Page::slow(&hands, Ok(PRICE), Duration::from_secs(3_600));
        let begun = tokio::time::Instant::now();
        assert_eq!(sats(&rate_of(&page, &hands)).await, None);
        assert!(begun.elapsed() <= ANSWER_WITHIN, "{:?}", begun.elapsed());
    }

    /// Whoever hangs up while the page is asked leaves the answer to the others.
    #[tokio::test(start_paused = true)]
    async fn a_caller_who_hangs_up_does_not_end_the_question() {
        let hands = Hands::new();
        let page = Page::slow(&hands, Ok(PRICE), Duration::from_secs(2));
        let rate = rate_of(&page, &hands);
        assert!(
            timeout(Duration::from_secs(1), rate.current(None))
                .await
                .is_err()
        );
        assert_eq!(sats(&rate).await, Some(2_037));
        assert_eq!(page.asked(), 1);
    }
}
