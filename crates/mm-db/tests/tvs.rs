//! The TV a person has approved (`tvs_db`, PostgreSQL).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::Mutex;
use uuid::Uuid;

use mm_core::types::{PauseReason, RoomId, StreamId, UserId};
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::tvs_db::{self, Approved, NO_ACCESS, NewTv, Tv};
use mm_db::{Database, PgDatabase};

const SILENT: Duration = Duration::from_secs(35);
const GONE: Duration = Duration::from_secs(600);
const OVER: Duration = Duration::from_secs(3600);

async fn pool() -> Option<PgPool> {
    static MIGRATED: OnceLock<Mutex<bool>> = OnceLock::new();
    let pool = try_pool().await?;
    let mut done = MIGRATED.get_or_init(|| Mutex::new(false)).lock().await;
    if !*done {
        mm_db::run_pg_migrations(&pool).await.expect("migrations should apply cleanly");
        *done = true;
    }
    Some(pool)
}

macro_rules! pool_or_skip {
    () => {
        match pool().await {
            Some(pool) => pool,
            None => {
                eprintln!("MM_DATABASE_URL not set — skipping");
                return;
            }
        }
    };
}

fn person() -> String {
    format!("@tv-{}:test", Uuid::new_v4().simple())
}

/// A fingerprint nobody else has.
fn hash() -> [u8; 32] {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    [*a.as_bytes(), *b.as_bytes()].concat().try_into().unwrap()
}

async fn broadcast(pool: &PgPool) -> String {
    let db = PgDatabase::from_pool(pool.clone());
    let room = db
        .get_or_create_room(&RoomId(format!("!tvs-{}:test", Uuid::new_v4().simple())))
        .await
        .expect("create room");
    db.create_stream(room.id, &UserId("@nova:test".into()), Some("Evening show"), "video", None, None, "core")
        .await
        .expect("create stream")
        .id
}

fn viewer(stream: &str) -> String {
    format!("viewer-{stream}-tv-{}", Uuid::new_v4().simple())
}

async fn approve(pool: &PgPool, who: &str, stream: &str, hash: Option<&[u8; 32]>) -> Approved {
    approve_as(pool, who, stream, hash, ("Living Room", "Nova")).await
}

/// What would be refused is refused before the seat is taken, and in the same way.
async fn approve_as(
    pool: &PgPool,
    who: &str,
    stream: &str,
    hash: Option<&[u8; 32]>,
    (name, host_name): (&str, &str),
) -> Approved {
    let viewer_id = viewer(stream);
    let new = NewTv {
        user_id: who,
        stream_id: stream,
        viewer_id: &viewer_id,
        secret_hash: hash,
        silent: SILENT,
        name,
        host_name,
    };
    let refused = tvs_db::refused(pool, &new).await.expect("ask first");
    let answer = tvs_db::approve(pool, &new).await.expect("approve");
    let is_refusal = matches!(answer, Approved::NoTv | Approved::NotYours);
    assert_eq!(refused, is_refusal.then(|| answer.clone()));
    answer
}

async fn tv_of(pool: &PgPool, who: &str) -> Option<Tv> {
    tvs_db::of_person(pool, who).await.expect("read the TV")
}

/// Move the row's clock back.
async fn silent_for(pool: &PgPool, who: &str, time: Duration) {
    sqlx::query("UPDATE mm_tvs SET seen_at = now() - make_interval(secs => $2) WHERE user_id = $1")
        .bind(who)
        .bind(time.as_secs_f64())
        .execute(pool)
        .await
        .expect("move the clock");
}

#[tokio::test]
async fn the_row_says_what_plays_where() {
    let pool = pool_or_skip!();
    let (ann, stream, secret) = (person(), broadcast(&pool).await, hash());
    assert!(tv_of(&pool, &ann).await.is_none());
    assert_eq!(approve(&pool, &ann, &stream, Some(&secret)).await, Approved::New { old_viewer: None });

    let tv = tv_of(&pool, &ann).await.expect("a TV");
    assert_eq!((tv.user_id.as_str(), tv.stream_id.as_str()), (ann.as_str(), stream.as_str()));
    assert_eq!((tv.name.as_str(), tv.host_name.as_str(), tv.shows.as_str()), ("Living Room", "Nova", "connecting"));
    assert_eq!((tv.title.as_deref(), tv.media_type.as_str()), (Some("Evening show"), "video"));
    assert!(tv.active && !tv.paused && !tv.encrypted);
    assert!(tv.room_id.starts_with("!tvs-"), "{}", tv.room_id);
    assert_eq!(tv.host_user_id, "@nova:test");
    assert!(tv.viewer_id.starts_with(&format!("viewer-{stream}-tv-")));
    assert!((0.0..5.0).contains(&tv.silent_secs), "{}", tv.silent_secs);

    let db = PgDatabase::from_pool(pool.clone());
    db.mark_stream_paused(&StreamId(stream.clone()), PauseReason::Host, chrono::Utc::now()).await.unwrap();
    assert!(tv_of(&pool, &ann).await.unwrap().paused);
    sqlx::query("UPDATE mm_streams SET status = 'ended', ended_at = now() WHERE id = $1")
        .bind(&stream)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!tv_of(&pool, &ann).await.unwrap().active);
}

/// The answer to an approval can get lost, and then the phone asks again.
#[tokio::test]
async fn approving_the_same_again_changes_nothing() {
    let pool = pool_or_skip!();
    let (ann, stream, secret) = (person(), broadcast(&pool).await, hash());
    approve(&pool, &ann, &stream, Some(&secret)).await;
    let before = tv_of(&pool, &ann).await.unwrap();
    tvs_db::asked(&pool, &secret, "playing", Some(&stream)).await.unwrap();
    silent_for(&pool, &ann, SILENT - Duration::from_secs(5)).await;

    for hash in [Some(&secret), None] {
        assert_eq!(approve(&pool, &ann, &stream, hash).await, Approved::Same);
    }
    let after = tv_of(&pool, &ann).await.unwrap();
    assert_eq!((after.viewer_id, after.approved_at), (before.viewer_id, before.approved_at));
    assert_eq!(after.shows, "playing");
    assert!(after.silent_secs < 5.0, "somebody has just been at the TV");
}

#[tokio::test]
async fn another_broadcast_or_another_tv_takes_the_row_over() {
    let pool = pool_or_skip!();
    let (ann, first, second) = (person(), broadcast(&pool).await, broadcast(&pool).await);
    let (living_room, kitchen) = (hash(), hash());
    approve(&pool, &ann, &first, Some(&living_room)).await;
    tvs_db::asked(&pool, &living_room, "playing", Some(&first)).await.unwrap();

    // The same TV, another broadcast: the phone need not know the fingerprint.
    for (stream, secret) in [(&second, None), (&first, Some(&living_room)), (&first, Some(&kitchen))] {
        let old = tv_of(&pool, &ann).await.unwrap().viewer_id;
        let answer = approve(&pool, &ann, stream, secret).await;
        assert_eq!(answer, Approved::New { old_viewer: Some(old.clone()) });
        let tv = tv_of(&pool, &ann).await.unwrap();
        assert_eq!((&tv.stream_id, tv.shows.as_str()), (stream, "connecting"));
        assert_ne!(tv.viewer_id, old);
    }
    assert!(tvs_db::of_secret(&pool, &living_room).await.unwrap().is_none(), "the first TV is out");
    assert_eq!(tvs_db::of_secret(&pool, &kitchen).await.unwrap().unwrap().user_id, ann);
}

#[tokio::test]
async fn without_a_fingerprint_there_has_to_be_a_tv() {
    let pool = pool_or_skip!();
    let (ann, stream) = (person(), broadcast(&pool).await);
    assert_eq!(approve(&pool, &ann, &stream, None).await, Approved::NoTv);
    assert!(tv_of(&pool, &ann).await.is_none());

    // Another app has the TV by now, perhaps: the phone has to open it again.
    let secret = hash();
    approve(&pool, &ann, &stream, Some(&secret)).await;
    silent_for(&pool, &ann, SILENT + Duration::from_secs(1)).await;
    let other = broadcast(&pool).await;
    assert_eq!(approve(&pool, &ann, &other, None).await, Approved::NoTv);
    assert_eq!(tv_of(&pool, &ann).await.unwrap().stream_id, stream, "nothing has changed");
    assert!(matches!(approve(&pool, &ann, &other, Some(&secret)).await, Approved::New { .. }));
}

/// A page that has heard its last word closes. Only its secret shows that somebody opened it again.
#[tokio::test]
async fn a_tv_that_has_heard_its_last_word_does_not_go_on() {
    let pool = pool_or_skip!();
    let (ann, first, second) = (person(), broadcast(&pool).await, broadcast(&pool).await);
    let secret = hash();
    approve(&pool, &ann, &first, Some(&secret)).await;
    let viewer = tv_of(&pool, &ann).await.unwrap().viewer_id;
    tvs_db::says(&pool, &viewer, NO_ACCESS).await.unwrap();
    for stream in [&first, &second] {
        assert_eq!(approve(&pool, &ann, stream, None).await, Approved::NoTv);
    }
    assert_eq!(approve(&pool, &ann, &first, Some(&secret)).await, Approved::Same);
    assert_eq!(tv_of(&pool, &ann).await.unwrap().shows, "connecting");

    let db = PgDatabase::from_pool(pool.clone());
    assert!(db.end_stream_if_active(&StreamId(first)).await.unwrap());
    assert_eq!(approve(&pool, &ann, &second, None).await, Approved::NoTv);
    assert!(matches!(approve(&pool, &ann, &second, Some(&secret)).await, Approved::New { .. }));
}

/// A second phone may send no names. What is known already stays, if it is still true.
#[tokio::test]
async fn names_that_are_not_sent_stay() {
    let pool = pool_or_skip!();
    let (ann, first, second, secret) = (person(), broadcast(&pool).await, broadcast(&pool).await, hash());
    let names = async || {
        let tv = tv_of(&pool, &ann).await.unwrap();
        (tv.name, tv.host_name)
    };
    let are = |name: &str, host: &str| (name.to_string(), host.to_string());
    approve(&pool, &ann, &first, Some(&secret)).await;
    approve_as(&pool, &ann, &first, None, ("", "")).await;
    assert_eq!(names().await, are("Living Room", "Nova"));
    approve_as(&pool, &ann, &first, None, ("Den", "Nova Lee")).await;
    assert_eq!(names().await, are("Den", "Nova Lee"));
    approve_as(&pool, &ann, &second, None, ("", "")).await;
    assert_eq!(names().await, are("Den", ""), "another broadcast has another host");
    approve_as(&pool, &ann, &second, Some(&hash()), ("", "")).await;
    assert_eq!(names().await, are("", ""), "another TV");
}

/// Somebody works on the table for long: every question ends, and gives its connection back. In a
/// copy of the table, because the other tests use it at the same time.
#[tokio::test]
async fn a_locked_table_takes_nobodys_connection() {
    let pool = pool_or_skip!();
    let copy = format!("locked_{}", Uuid::new_v4().simple());
    for sql in [
        format!("CREATE SCHEMA {copy}"),
        format!("CREATE TABLE {copy}.mm_tvs (LIKE public.mm_tvs INCLUDING ALL)"),
    ] {
        sqlx::query(&sql).execute(&pool).await.unwrap();
    }
    let mut lock = pool.begin().await.unwrap();
    sqlx::query(&format!("LOCK TABLE {copy}.mm_tvs IN ACCESS EXCLUSIVE MODE")).execute(&mut *lock).await.unwrap();
    let path = [("search_path", format!("{copy},public"))];
    let small = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone().options(path))
        .await
        .unwrap();
    let start = Instant::now();
    assert!(tvs_db::of_secret(&small, &hash()).await.is_err());
    assert!(tvs_db::stop(&small, "@ann:test").await.is_err());
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
    sqlx::query("SELECT 1").execute(&small).await.expect("the only connection is free");
    lock.rollback().await.unwrap();
    assert!(tvs_db::of_secret(&small, &hash()).await.unwrap().is_none());
    sqlx::query(&format!("DROP SCHEMA {copy} CASCADE")).execute(&pool).await.unwrap();
}

/// The page learns only with its next question that it has another broadcast now.
#[tokio::test]
async fn what_a_tv_says_counts_only_for_the_broadcast_it_has() {
    let pool = pool_or_skip!();
    let (ann, first, second, secret) = (person(), broadcast(&pool).await, broadcast(&pool).await, hash());
    approve(&pool, &ann, &first, Some(&secret)).await;
    approve(&pool, &ann, &second, None).await;
    for of in [Some(first.as_str()), None] {
        let tv = tvs_db::asked(&pool, &secret, "playing", of).await.unwrap().unwrap();
        assert_eq!(tv.stream_id, second);
        assert_eq!(tv_of(&pool, &ann).await.unwrap().shows, "connecting");
    }
    tvs_db::asked(&pool, &secret, "playing", Some(&second)).await.unwrap();
    assert_eq!(tv_of(&pool, &ann).await.unwrap().shows, "playing");
}

/// A refused TV closes. What it said before must not be all the person is told.
#[tokio::test]
async fn a_refusal_stays_until_the_tv_is_approved_anew() {
    let pool = pool_or_skip!();
    let (ann, stream, secret) = (person(), broadcast(&pool).await, hash());
    approve(&pool, &ann, &stream, Some(&secret)).await;
    let viewer = tv_of(&pool, &ann).await.unwrap().viewer_id;
    tvs_db::says(&pool, &viewer, NO_ACCESS).await.unwrap();
    tvs_db::asked(&pool, &secret, "connecting", Some(&stream)).await.unwrap();
    assert_eq!(tv_of(&pool, &ann).await.unwrap().shows, NO_ACCESS);
    approve(&pool, &ann, &stream, Some(&hash())).await;
    assert_eq!(tv_of(&pool, &ann).await.unwrap().shows, "connecting");
}

#[tokio::test]
async fn a_page_that_closes_takes_its_row_along() {
    let pool = pool_or_skip!();
    let (ann, stream, secret) = (person(), broadcast(&pool).await, hash());
    approve(&pool, &ann, &stream, Some(&secret)).await;
    let viewer = tv_of(&pool, &ann).await.unwrap().viewer_id;
    assert_eq!(tvs_db::closes(&pool, &hash()).await.unwrap(), None);
    assert_eq!(tvs_db::closes(&pool, &secret).await.unwrap(), Some(viewer));
    assert!(tv_of(&pool, &ann).await.is_none());
}

#[tokio::test]
async fn the_tv_of_somebody_else_cannot_be_taken_with_its_fingerprint() {
    let pool = pool_or_skip!();
    let (ann, bob, stream, secret) = (person(), person(), broadcast(&pool).await, hash());
    approve(&pool, &ann, &stream, Some(&secret)).await;
    assert_eq!(approve(&pool, &bob, &stream, Some(&secret)).await, Approved::NotYours);
    assert!(tv_of(&pool, &bob).await.is_none());

    // Nor does trying cost Bob the TV he has.
    let own = hash();
    approve(&pool, &bob, &stream, Some(&own)).await;
    assert_eq!(approve(&pool, &bob, &stream, Some(&secret)).await, Approved::NotYours);
    assert_eq!(tvs_db::of_secret(&pool, &own).await.unwrap().unwrap().user_id, bob);
    assert_eq!(tvs_db::of_secret(&pool, &secret).await.unwrap().unwrap().user_id, ann);
}

/// Two taps, or two phones, at the same moment: one of them comes second and says whom to hang
/// up on. Nobody is left on the media server without a row.
#[tokio::test]
async fn two_approvals_at_the_same_moment_leave_one_tv() {
    let pool = pool_or_skip!();
    let stream = broadcast(&pool).await;
    for _ in 0..20 {
        let (ann, one, two) = (person(), hash(), hash());
        let (a, b) = tokio::join!(
            approve(&pool, &ann, &stream, Some(&one)),
            approve(&pool, &ann, &stream, Some(&two)),
        );
        let olds: Vec<_> = [a, b]
            .into_iter()
            .filter_map(|answer| match answer {
                Approved::New { old_viewer } => old_viewer,
                other => panic!("{other:?}"),
            })
            .collect();
        let left = tv_of(&pool, &ann).await.unwrap().viewer_id;
        assert_eq!(olds.len(), 1, "one was first");
        assert_ne!(olds[0], left);
    }
    // And the same approval twice at once is one approval.
    let (ann, secret) = (person(), hash());
    let (a, b) = tokio::join!(
        approve(&pool, &ann, &stream, Some(&secret)),
        approve(&pool, &ann, &stream, Some(&secret)),
    );
    assert!(matches!((&a, &b), (Approved::New { old_viewer: None }, Approved::Same) | (Approved::Same, Approved::New { old_viewer: None })), "{a:?} {b:?}");
}

#[tokio::test]
async fn the_tv_asks_with_its_secret_and_says_what_it_shows() {
    let pool = pool_or_skip!();
    let (ann, stream, secret) = (person(), broadcast(&pool).await, hash());
    assert!(tvs_db::asked(&pool, &secret, "playing", None).await.unwrap().is_none());
    approve(&pool, &ann, &stream, Some(&secret)).await;
    silent_for(&pool, &ann, SILENT).await;
    let tv = tvs_db::asked(&pool, &secret, "playing", Some(&stream)).await.unwrap().expect("a TV");
    assert_eq!(tv.user_id, ann);
    let tv = tv_of(&pool, &ann).await.unwrap();
    assert_eq!(tv.shows, "playing");
    assert!(tv.silent_secs < 5.0);

    assert_eq!(tvs_db::stop(&pool, &ann).await.unwrap(), Some(tv.viewer_id));
    assert_eq!(tvs_db::stop(&pool, &ann).await.unwrap(), None);
    assert!(tvs_db::asked(&pool, &secret, "playing", Some(&stream)).await.unwrap().is_none());
    assert!(tvs_db::of_secret(&pool, &secret).await.unwrap().is_none());
}

#[tokio::test]
async fn whose_tv_a_viewer_id_is() {
    let pool = pool_or_skip!();
    let (ann, bob, stream) = (person(), person(), broadcast(&pool).await);
    approve(&pool, &ann, &stream, Some(&hash())).await;
    approve(&pool, &bob, &stream, Some(&hash())).await;
    let (a, b) = (tv_of(&pool, &ann).await.unwrap().viewer_id, tv_of(&pool, &bob).await.unwrap().viewer_id);
    let stranger = viewer(&stream);
    let mut found: Vec<(String, String)> = tvs_db::among(&pool, &[&a, &b, &stranger])
        .await
        .unwrap()
        .into_iter()
        .map(|tv| (tv.viewer_id, tv.user_id))
        .collect();
    found.sort();
    let mut expected = vec![(a, ann), (b, bob)];
    expected.sort();
    assert_eq!(found, expected);
    assert!(tvs_db::among(&pool, &[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_tv_plays_for_its_person_while_it_is_heard_of() {
    let pool = pool_or_skip!();
    let (ann, stream, other) = (person(), broadcast(&pool).await, broadcast(&pool).await);
    let plays = async |stream: &str| tvs_db::plays_for(&pool, &ann, stream, SILENT).await.unwrap();
    assert!(!plays(&stream).await);
    approve(&pool, &ann, &stream, Some(&hash())).await;
    assert!(plays(&stream).await);
    assert!(!plays(&other).await, "only this broadcast");
    let viewer = tv_of(&pool, &ann).await.unwrap().viewer_id;
    let there = async |listed: &[&str]| {
        let tvs = tvs_db::there(&pool, listed, SILENT).await.unwrap();
        tvs.iter().any(|tv| tv.viewer_id == viewer)
    };
    assert!(there(&[]).await, "it is on no list, and has just asked");
    silent_for(&pool, &ann, SILENT + Duration::from_secs(1)).await;
    assert!(!plays(&stream).await && !there(&[]).await);
    assert!(there(&[&viewer]).await);
    // A media server has it on its list, although the TV itself does not ask.
    assert_eq!(tvs_db::seen(&pool, &[&viewer, "viewer-x-tv-y"]).await.unwrap(), 1);
    assert!(plays(&stream).await);
}

#[tokio::test]
async fn tvs_that_are_gone_and_those_of_old_broadcasts_are_forgotten() {
    let pool = pool_or_skip!();
    let (here, gone, just_over, long_over) = (person(), person(), person(), person());
    for who in [&here, &gone, &just_over, &long_over] {
        approve(&pool, who, &broadcast(&pool).await, Some(&hash())).await;
    }
    silent_for(&pool, &here, GONE - Duration::from_secs(30)).await;
    silent_for(&pool, &gone, GONE + Duration::from_secs(30)).await;
    for (who, ago) in [(&just_over, OVER - Duration::from_secs(60)), (&long_over, OVER + Duration::from_secs(60))] {
        sqlx::query(
            "UPDATE mm_streams SET status = 'ended', ended_at = now() - make_interval(secs => $2)
              WHERE id = (SELECT stream_id FROM mm_tvs WHERE user_id = $1)",
        )
        .bind(who)
        .bind(ago.as_secs_f64())
        .execute(&pool)
        .await
        .unwrap();
    }
    assert!(tvs_db::tidy(&pool, None, OVER).await.unwrap() >= 1);
    assert!(tv_of(&pool, &gone).await.is_some(), "nobody could have heard of it");
    assert!(tv_of(&pool, &long_over).await.is_none());
    assert!(tvs_db::tidy(&pool, Some(GONE), OVER).await.unwrap() >= 1);
    assert!(tv_of(&pool, &here).await.is_some());
    assert!(tv_of(&pool, &just_over).await.is_some(), "the TV can still hear that it is over");
    assert!(tv_of(&pool, &gone).await.is_none());
    assert!(tv_of(&pool, &long_over).await.is_none());
}
