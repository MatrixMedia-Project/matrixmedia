//! MatrixMedia Advertising Engine (Phase 9)
//!
//! Provides ad creative management, rule-based insertion, server-enforced
//! ad breaks (SGAI) for live streams, and client-side ad decisions for VoD.
//!
//! Two-tier system: platform ads (operator-managed, priority) + streamer ads
//! (creator-managed).

pub mod config;
pub mod conversion;
pub mod conversion_db;
pub mod creative;
pub mod decision;
pub mod enforcement;
pub mod impression;
pub mod lifecycle;
pub mod platform_policy;
pub mod rules;
pub mod stats;
pub mod viewability;

pub use config::AdvertisingConfig;
pub use creative::{AdCreative, AdSlot, AdStatus, CreativeService, OwnerType, clean_click_through};
pub use decision::{AdDecision, AdDecisionEngine, StreamAdContext};
pub use enforcement::{AdCompletionProof, ChallengeData};
pub use impression::{AdEvent, AdImpression, DeliveryStats, ImpressionService};
pub use rules::{AdRule, RuleType};
pub use stats::StatsService;
pub use viewability::{meets_mrc_viewable, ViewabilitySignal, MRC_CONTINUOUS_SECS, MRC_COVERAGE_PCT};
