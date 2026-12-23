//! Cards registry domain: declaration, lookup, reconciliation, resolution,
//! concrete operations, and HTTP routes.

pub mod lookup;
pub mod mapping;
pub mod operations;
pub mod reconciler;
pub mod resolve;
pub mod routes;
pub mod service;

pub use operations::{
    authorize_card_at, authorize_card_objects, authorize_card_ref, authorize_card_uid,
    card_resource, get_card_by_ref_for, get_card_for, get_card_objects_by_ref_for, list_cards_for,
    require_visible,
};
pub use routes::cards_router;
