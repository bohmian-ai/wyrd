//! Where workspace deletions are recorded outside the database (`[deletion]`,
//! `WYRD_DELETION_*`).

use std::time::Duration;

use serde::Deserialize;
use wyrd_server_foundation::ConfigError;

use super::env_opt;

/// Longest accepted backup retention, in days.
const MAX_RETENTION_DAYS: u32 = 3650;

/// What the deployment says about its backups, so a restore cannot bring a
/// deleted workspace back.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletionConfig {
    /// Storage URL that keeps deletion decisions
    /// (`WYRD_DELETION_JOURNAL_URL`), in the form of `WYRD_STORAGE_URL` and
    /// reached with the same credentials. It must not be rolled back with a
    /// restore. Unset, decisions are kept in the deployment's own object
    /// store, which survives a database restore but not a restore of both.
    #[serde(default)]
    pub journal_url: Option<String>,
    /// Days the deployment's backups keep data
    /// (`WYRD_DELETION_BACKUP_RETENTION_DAYS`). Unset, a finished deletion
    /// reports that the expiry of its retained copies is unknown.
    #[serde(default)]
    pub backup_retention_days: Option<u32>,
}

impl DeletionConfig {
    /// How long backups keep data, when stated.
    #[must_use]
    pub fn backup_retention(&self) -> Option<Duration> {
        self.backup_retention_days
            .map(|days| Duration::from_hours(24 * u64::from(days)))
    }

    /// Validates the section.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] for a retention outside 1 to 3650 days.
    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        match self.backup_retention_days {
            Some(days) if !(1..=MAX_RETENTION_DAYS).contains(&days) => Err(ConfigError::Invalid {
                message: format!(
                    "deletion: backup_retention_days must be 1 to {MAX_RETENTION_DAYS}"
                ),
            }),
            _ => Ok(()),
        }
    }

    /// Applies `WYRD_DELETION_*` overrides.
    ///
    /// # Errors
    /// Returns [`ConfigError`] for an empty override or a retention that is
    /// not a whole number of days.
    pub(super) fn apply_env(&mut self) -> Result<(), ConfigError> {
        if let Some(url) = env_opt("WYRD_DELETION_JOURNAL_URL")? {
            self.journal_url = Some(url);
        }
        if let Some(days) = env_opt("WYRD_DELETION_BACKUP_RETENTION_DAYS")? {
            self.backup_retention_days =
                Some(days.parse().map_err(|error| ConfigError::BadEnvVar {
                    key: "WYRD_DELETION_BACKUP_RETENTION_DAYS".to_owned(),
                    message: format!("{error}"),
                })?);
        }
        Ok(())
    }
}
