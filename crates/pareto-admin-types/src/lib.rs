//! Admin API response views.
//!
//! Every type here is a wire shape: its field names, field types and serde
//! attributes are the contract the console and `/openapi.json` rely on. The
//! contract tests serialize each type and compare the exact JSON.
//!
//! Request input bodies stay with their handlers; this crate owns responses
//! only. The `From` impls that build a view from a domain row live next to the
//! view.

pub mod alias;
pub mod benchmark;
pub mod catalog;
pub mod combo;
pub mod provider;

pub use alias::{AliasListResponse, AliasRowView};
pub use benchmark::{
    BenchmarkSourceStatusView, BenchmarkSyncCountsView, BenchmarkSyncResponse,
    BenchmarkSyncResultView, BenchmarkSyncRunView, BenchmarkSyncStatusView, ImportOutcomeView,
    QualityOverrideView,
};
pub use catalog::{ModelTestRow, ModelView, OfferingTestView, OfferingView, PriceView};
pub use combo::{ComboView, MemberView, StickinessView};
pub use provider::{CredentialTestView, CredentialView, ProviderView};
