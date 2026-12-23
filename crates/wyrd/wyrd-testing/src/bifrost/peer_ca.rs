//! Server-side peer-TLS materialization over [`wyrd_dev_fixtures::peer_ca`].
//!
//! Certificate authority generation and leaf issuance live in
//! `wyrd-dev-fixtures::peer_ca` so server-free crates do not pull in
//! `wyrd-testing` or `wyrd-server`. This module re-exports those types and
//! provides the conversion into the server harness's [`TestBifrostPeerTls`].

use std::path::Path;

pub use wyrd_dev_fixtures::peer_ca::{BifrostPeerCa, BifrostPeerLeaf, PeerCaError, PeerTlsBundle};

use crate::server::TestBifrostPeerTls;

impl From<PeerTlsBundle> for TestBifrostPeerTls {
    fn from(bundle: PeerTlsBundle) -> Self {
        Self {
            dir: bundle.dir,
            certificate_path: bundle.certificate_path,
            private_key_path: bundle.private_key_path,
            ca_path: bundle.ca_path,
            server_name: bundle.server_name,
        }
    }
}

/// Writes one replica's CA, certificate, and key under `directory/<label>` and
/// returns the server harness [`TestBifrostPeerTls`] configuration handle.
///
/// # Errors
///
/// Returns [`PeerCaError::Generate`] when issuance fails or
/// [`PeerCaError::Write`] when a PEM file cannot be written.
pub fn materialize_peer_tls(
    authority: &BifrostPeerCa,
    directory: &Path,
    label: &str,
) -> Result<TestBifrostPeerTls, PeerCaError> {
    authority.write_bundle(directory, label).map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::{BifrostPeerCa, materialize_peer_tls};

    /// Materializing writes a complete replica identity under one directory.
    ///
    /// # Panics
    ///
    /// Panics when generation or any PEM write fails.
    #[test]
    fn materialize_writes_a_complete_replica_identity() {
        let directory = tempfile::tempdir().expect("temporary root");
        let authority = BifrostPeerCa::generate("bifrost-peer.test").expect("authority generates");
        let tls = materialize_peer_tls(&authority, directory.path(), "oracle-0")
            .expect("material writes");

        assert!(tls.certificate_path.is_file());
        assert!(tls.private_key_path.is_file());
        assert!(tls.ca_path.is_file());
        assert_eq!(tls.server_name, "bifrost-peer.test");
    }
}
