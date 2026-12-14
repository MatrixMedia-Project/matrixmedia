//! The webhook slot count follows the Postgres pool size the server starts
//! with. Its own test binary: the slots are process-wide and set once.

use mm_api::monetization::{init_webhook_slots, webhook_slots};

#[test]
fn startup_pool_size_sets_the_webhook_slots() {
    init_webhook_slots(4);
    assert_eq!(webhook_slots(), 1, "a pool of 4 leaves one webhook slot");
    // Set once, at startup: a later call changes nothing.
    init_webhook_slots(20);
    assert_eq!(webhook_slots(), 1);
}
