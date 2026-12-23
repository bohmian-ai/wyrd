//! Browser RUM Bifrost tables.
//!
//! `bifrost.rum.events` holds every accepted browser event of every tenant
//! RUM application.

mod events;

pub use events::EventsTable;
