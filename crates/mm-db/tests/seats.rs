//! Viewer seats: taking one (`Database::take_seat`, against PostgreSQL and SQLite) and giving
//! the seats of viewers who are gone back (`seats_db`, PostgreSQL).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::sync::Mutex;

use mm_core::types::{ParticipantRole, PauseReason, RoomId, StreamId, UserId};
use mm_db::seats_db::{self, ViewerSeat};
use mm_db::sqlite::SqliteDatabase;
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_db::{Database, PgDatabase, SeatAnswer};

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<Mutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| Mutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool).await.expect("migrations should apply cleanly");
        *applied = true;
    }
}

macro_rules! pool_or_skip {
    () => {
        match try_pool().await {
            Some(pool) => {
                ensure_migrations(&pool).await;
                pool
            }
            None => {
                eprintln!("MM_DATABASE_URL not set — skipping");
                return;
            }
        }
    };
}

fn person(name: &str) -> UserId {
    UserId(format!("@{name}:test"))
}

/// A live stream with its host seated, in a room of its own.
async fn live_stream(db: &dyn Database) -> StreamId {
    let room = db
        .get_or_create_room(&RoomId(format!("!seats-{}:test", uuid::Uuid::new_v4().simple())))
        .await
        .expect("create room");
    let host = person("host");
    let stream = db
        .create_stream(room.id, &host, Some("live"), "video", None, None, "core")
        .await
        .expect("create stream");
    let id = StreamId(stream.id);
    db.add_participant(&id, &host, ParticipantRole::Host, None).await.expect("seat the host");
    id
}

/// How many seats the stream's room has, the host's included.
async fn set_seats(pool: &PgPool, stream: &StreamId, seats: i32) {
    sqlx::query(
        "UPDATE mm_rooms SET max_participants = $1
          WHERE id = (SELECT room_id FROM mm_streams WHERE id = $2)",
    )
    .bind(seats)
    .bind(&stream.0)
    .execute(pool)
    .await
    .expect("set the seats");
}

/// (seats taken now, the most there were), as stored on the stream.
async fn counts(pool: &PgPool, stream: &StreamId) -> (i32, i32) {
    sqlx::query_as("SELECT participant_count, peak_participants FROM mm_streams WHERE id = $1")
        .bind(&stream.0)
        .fetch_one(pool)
        .await
        .expect("read the counts")
}

async fn left_at(pool: &PgPool, seat: &ViewerSeat) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT left_at FROM mm_participants WHERE id = $1")
        .bind(&seat.id)
        .fetch_one(pool)
        .await
        .expect("read left_at")
}

async fn seats_of(pool: &PgPool, stream: &StreamId) -> Vec<ViewerSeat> {
    seats_db::live_viewer_seats(pool)
        .await
        .expect("read the seats")
        .into_iter()
        .filter(|s| s.stream_id == stream.0)
        .collect()
}

/// Take the stream and its room away again. Test programs that run later in the same database
/// empty `mm_streams`, which a seat left behind would refuse.
async fn tidy(pool: &PgPool, stream: &StreamId) {
    let room: i64 = sqlx::query_scalar("SELECT room_id FROM mm_streams WHERE id = $1")
        .bind(&stream.0)
        .fetch_one(pool)
        .await
        .expect("the stream's room");
    for table in ["mm_participants WHERE stream_id", "mm_streams WHERE id"] {
        sqlx::query(&format!("DELETE FROM {table} = $1"))
            .bind(&stream.0)
            .execute(pool)
            .await
            .expect(table);
    }
    sqlx::query("DELETE FROM mm_rooms WHERE id = $1")
        .bind(room)
        .execute(pool)
        .await
        .expect("remove the room");
}

fn seated(answer: &SeatAnswer) -> bool {
    matches!(answer, SeatAnswer::Seated(_))
}

const LONG_AGO: Duration = Duration::from_secs(300);

/// Count and insert are one step: of many joins at the same moment exactly one gets the
/// last seat, and the stored number is the number of seats.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joins_at_the_same_moment_cannot_share_the_last_seat() {
    let pool = pool_or_skip!();
    let db = Arc::new(PgDatabase::from_pool(pool.clone()));
    for round in 0..5 {
        let stream = live_stream(db.as_ref()).await;
        set_seats(&pool, &stream, 3).await;
        assert!(seated(&db.take_seat(&stream, &person("first")).await.unwrap()));

        let start = Arc::new(tokio::sync::Barrier::new(8));
        let mut joins = tokio::task::JoinSet::new();
        for n in 0..8 {
            let (db, stream, start) = (db.clone(), stream.clone(), start.clone());
            joins.spawn(async move {
                start.wait().await;
                db.take_seat(&stream, &person(&format!("late-{n}"))).await.expect("take a seat")
            });
        }
        let answers = joins.join_all().await;
        let in_ = answers.iter().filter(|a| seated(a)).count();
        let full = answers.iter().filter(|a| matches!(a, SeatAnswer::Full)).count();
        assert_eq!((in_, full), (1, 7), "round {round}");
        assert_eq!(counts(&pool, &stream).await, (3, 3), "round {round}");
        tidy(&pool, &stream).await;
    }
}

/// Seats taken at the same moment are all in the stored number.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joins_at_the_same_moment_are_all_counted() {
    let pool = pool_or_skip!();
    let db = Arc::new(PgDatabase::from_pool(pool.clone()));
    for round in 0..5 {
        let stream = live_stream(db.as_ref()).await;
        let mut joins = tokio::task::JoinSet::new();
        for n in 0..12 {
            let (db, stream) = (db.clone(), stream.clone());
            joins.spawn(async move { db.take_seat(&stream, &person(&format!("v-{n}"))).await });
        }
        assert!(joins.join_all().await.iter().all(|a| seated(a.as_ref().unwrap())));
        assert_eq!(counts(&pool, &stream).await, (13, 13), "round {round}");
        tidy(&pool, &stream).await;
    }
}

/// A viewer who holds a seat keeps it in a full room, a freed one needs room again, and an
/// ended stream has no seats.
async fn a_seat_is_kept_lost_and_taken_again(db: &dyn Database, stream: &StreamId) {
    let (ann, bob) = (person("ann"), person("bob"));
    let SeatAnswer::Seated(first) = db.take_seat(stream, &ann).await.unwrap() else {
        panic!("there is room")
    };
    assert_eq!((first.role.as_str(), first.user_id.as_str()), ("viewer", "@ann:test"));

    // Full now (the host and Ann): a reload keeps Ann's seat, Bob gets none.
    let SeatAnswer::Seated(again) = db.take_seat(stream, &ann).await.unwrap() else {
        panic!("a viewer who has a seat is not refused")
    };
    assert_eq!(again.id, first.id);
    assert!(matches!(db.take_seat(stream, &bob).await.unwrap(), SeatAnswer::Full));

    // Ann leaves, Bob takes the seat, and Ann finds the room full.
    db.remove_participant(stream, &mm_core::types::ParticipantId(first.id.clone())).await.unwrap();
    assert!(seated(&db.take_seat(stream, &bob).await.unwrap()));
    assert!(matches!(db.take_seat(stream, &ann).await.unwrap(), SeatAnswer::Full));

    db.end_stream_if_active(stream).await.unwrap();
    assert!(matches!(db.take_seat(stream, &ann).await.unwrap(), SeatAnswer::Ended));
    assert!(matches!(db.take_seat(stream, &bob).await.unwrap(), SeatAnswer::Ended));
}

#[tokio::test]
async fn a_seat_is_kept_lost_and_taken_again_in_postgres() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());
    let stream = live_stream(&db).await;
    set_seats(&pool, &stream, 2).await;
    a_seat_is_kept_lost_and_taken_again(&db, &stream).await;
    tidy(&pool, &stream).await;
}

#[tokio::test]
async fn a_seat_is_kept_lost_and_taken_again_in_sqlite() {
    let path = std::env::temp_dir().join(format!("mm-seats-{}.db", uuid::Uuid::new_v4().simple()));
    let url = format!("sqlite:{}?mode=rwc", path.display());
    let db = SqliteDatabase::new(&url).await.expect("open sqlite");
    db.migrate().await.expect("migrate sqlite");
    let stream = live_stream(&db).await;
    let raw = sqlx::SqlitePool::connect(&url).await.expect("open sqlite again");
    sqlx::query("UPDATE mm_rooms SET max_participants = 2").execute(&raw).await.unwrap();
    a_seat_is_kept_lost_and_taken_again(&db, &stream).await;
    let _ = std::fs::remove_file(path);
}

/// The number of seats goes down with the viewers, the highest number stays.
#[tokio::test]
async fn the_highest_number_of_viewers_stays() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());
    let stream = live_stream(&db).await;
    for n in 0..3 {
        db.take_seat(&stream, &person(&format!("v-{n}"))).await.unwrap();
    }
    assert_eq!(counts(&pool, &stream).await, (4, 4));

    // One leaves, the other two are gone.
    let seats = seats_of(&pool, &stream).await;
    db.remove_participant(&stream, &mm_core::types::ParticipantId(seats[0].id.clone()))
        .await
        .unwrap();
    let gone = [(&seats[1], LONG_AGO), (&seats[2], LONG_AGO)];
    assert_eq!(seats_db::give_back(&pool, &stream.0, &gone).await.unwrap(), 2);
    assert_eq!(counts(&pool, &stream).await, (1, 4));
    assert_eq!(seats_db::peak_participants(&pool, &stream.0).await.unwrap(), 4);
    tidy(&pool, &stream).await;
}

/// A freed seat says when its viewer was last seen, never a time before they joined.
#[tokio::test]
async fn a_freed_seat_ends_when_its_viewer_was_last_seen() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());
    let stream = live_stream(&db).await;
    for name in ["long", "short"] {
        db.take_seat(&stream, &person(name)).await.unwrap();
    }
    sqlx::query(
        "UPDATE mm_participants SET joined_at = now() - interval '1 hour'
          WHERE stream_id = $1 AND user_id = '@long:test'",
    )
    .bind(&stream.0)
    .execute(&pool)
    .await
    .unwrap();

    let seats = seats_of(&pool, &stream).await;
    let gone: Vec<_> = seats.iter().map(|s| (s, LONG_AGO)).collect();
    assert_eq!(seats_db::give_back(&pool, &stream.0, &gone).await.unwrap(), 2);
    for seat in &seats {
        let left = left_at(&pool, seat).await.expect("freed");
        if seat.user_id == "@long:test" {
            let ago = (Utc::now() - left).num_seconds();
            assert!((300..330).contains(&ago), "left {ago} s ago");
        } else {
            assert_eq!(left, seat.joined_at, "joined a moment ago");
        }
    }
    tidy(&pool, &stream).await;
}

/// What the freeing must not touch, even when asked to: the host, a viewer who joined again
/// since the seats were read, and any seat of a broadcast paused or ended meanwhile.
#[tokio::test]
async fn seats_that_must_stay_are_not_freed() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());

    // The host is not among the viewers' seats at all.
    let stream = live_stream(&db).await;
    db.take_seat(&stream, &person("ann")).await.unwrap();
    let seats = seats_of(&pool, &stream).await;
    assert_eq!(seats.len(), 1);
    assert_eq!(seats[0].user_id, "@ann:test");
    let host_id: String =
        sqlx::query_scalar("SELECT id FROM mm_participants WHERE stream_id = $1 AND role = 'host'")
            .bind(&stream.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    let host_joined: DateTime<Utc> =
        sqlx::query_scalar("SELECT joined_at FROM mm_participants WHERE id = $1")
            .bind(&host_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let host = ViewerSeat { id: host_id, joined_at: host_joined, ..seats[0].clone() };
    assert_eq!(seats_db::give_back(&pool, &stream.0, &[(&host, LONG_AGO)]).await.unwrap(), 0);

    // Ann joins again between the reading and the freeing.
    db.take_seat(&stream, &person("ann")).await.unwrap();
    assert_eq!(seats_db::give_back(&pool, &stream.0, &[(&seats[0], LONG_AGO)]).await.unwrap(), 0);

    // The host pauses.
    let seats = seats_of(&pool, &stream).await;
    assert!(!seats[0].paused);
    db.mark_stream_paused(&stream, PauseReason::Host, Utc::now()).await.unwrap();
    assert!(seats_of(&pool, &stream).await[0].paused);
    assert_eq!(seats_db::give_back(&pool, &stream.0, &[(&seats[0], LONG_AGO)]).await.unwrap(), 0);
    db.clear_stream_pause(&stream).await.unwrap();

    // The broadcast ends: its seats are not listed and not freed, so its numbers stay.
    db.end_stream_if_active(&stream).await.unwrap();
    assert!(seats_of(&pool, &stream).await.is_empty());
    assert_eq!(seats_db::give_back(&pool, &stream.0, &[(&seats[0], LONG_AGO)]).await.unwrap(), 0);
    assert_eq!(counts(&pool, &stream).await, (2, 2));
    tidy(&pool, &stream).await;
}

/// Viewers of a broadcast can be on relays while it is stored in a relay state, and for a
/// while after its relays were stopped (which stores it as `core`).
#[tokio::test]
async fn a_seat_knows_whether_its_viewer_can_be_on_a_relay() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());
    let stream = live_stream(&db).await;
    db.take_seat(&stream, &person("ann")).await.unwrap();
    assert!(!seats_of(&pool, &stream).await[0].on_relays);
    for change in [
        "UPDATE mm_streams SET media_path = 'relay_after_threshold' WHERE id = $1",
        "UPDATE mm_streams SET media_path = 'core', relays_stopped_at = now() WHERE id = $1",
    ] {
        sqlx::query(change).bind(&stream.0).execute(&pool).await.unwrap();
        assert!(seats_of(&pool, &stream).await[0].on_relays, "{change}");
    }
    tidy(&pool, &stream).await;
}

/// The guests who lost their seat on a stream, and only them.
#[tokio::test]
async fn guests_without_a_seat_are_found() {
    let pool = pool_or_skip!();
    let db = PgDatabase::from_pool(pool.clone());
    let stream = live_stream(&db).await;
    let gone = UserId("guest:11111111-1111-4111-8111-111111111111:gone".into());
    let here = UserId("guest:11111111-1111-4111-8111-111111111111:here".into());
    for user in [&gone, &here, &person("member")] {
        db.take_seat(&stream, user).await.unwrap();
    }
    let seats = seats_of(&pool, &stream).await;
    let lost: Vec<_> =
        seats.iter().filter(|s| s.user_id != here.0).map(|s| (s, LONG_AGO)).collect();
    assert_eq!(seats_db::give_back(&pool, &stream.0, &lost).await.unwrap(), 2);
    assert_eq!(seats_db::freed_guest_seats(&pool, &stream.0).await.unwrap(), vec![gone.0]);
    tidy(&pool, &stream).await;
}
