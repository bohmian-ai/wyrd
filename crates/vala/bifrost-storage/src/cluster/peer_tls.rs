//! Role-neutral mTLS identity for the Bifrost peer plane.
//!
//! Oracle dispatch, query forwarding, Scribe tail discovery, Forge leader
//! dialing, and lifecycle control all build their private channels from one
//! [`BifrostPeerTls`], so no peer role can reach a weaker transport.

/// Immutable role-neutral trust and client identity for the Bifrost peer plane.
#[derive(Clone)]
pub struct BifrostPeerTls {
    /// PEM-encoded dedicated Bifrost peer CA accepted for peer servers.
    ca_certificate_pem: Vec<u8>,
    /// DNS name required on the authenticated peer certificate.
    server_name: String,
    /// PEM leaf chain this process presents as its client identity.
    client_certificate_chain_pem: Vec<u8>,
    /// PEM private key paired with `client_certificate_chain_pem`.
    client_private_key_pem: secrecy::SecretString,
}

impl std::fmt::Debug for BifrostPeerTls {
    /// Formats only non-secret trust identity; key bytes never reach logs.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BifrostPeerTls")
            .field("server_name", &self.server_name)
            .field("ca_certificate_bytes", &self.ca_certificate_pem.len())
            .field(
                "client_certificate_bytes",
                &self.client_certificate_chain_pem.len(),
            )
            .field("client_private_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl BifrostPeerTls {
    /// Creates one immutable role-neutral peer identity from boot-loaded PEM bytes.
    ///
    /// The same material serves both directions of the peer plane: the private
    /// listener presents it to accept inbound connections, and every outbound
    /// dial presents it as the client identity. There is no role-specific
    /// variant, so a Scribe-only peer cannot skip a check an Oracle applies.
    #[must_use]
    pub fn new(
        ca_certificate_pem: Vec<u8>,
        server_name: String,
        client_certificate_chain_pem: Vec<u8>,
        client_private_key_pem: secrecy::SecretString,
    ) -> Self {
        Self {
            ca_certificate_pem,
            server_name,
            client_certificate_chain_pem,
            client_private_key_pem,
        }
    }

    /// Builds a peer identity that carries no usable certificate material.
    ///
    /// Only for in-crate unit fixtures that construct an owner requiring a peer
    /// identity but never dial through it. Any endpoint built from it fails to
    /// connect, which is the correct outcome for a fixture that must not reach
    /// the network.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unreachable_for_test() -> Self {
        Self {
            ca_certificate_pem: Vec::new(),
            server_name: "unreachable.invalid".to_owned(),
            client_certificate_chain_pem: Vec::new(),
            client_private_key_pem: secrecy::SecretString::from(String::new()),
        }
    }

    /// Returns the immutable CA trust bytes for sibling private services.
    #[must_use]
    pub fn ca_certificate_pem(&self) -> &[u8] {
        &self.ca_certificate_pem
    }

    /// Returns the certificate DNS identity shared by sibling private services.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Returns the leaf chain this process presents on the peer plane.
    #[must_use]
    pub fn client_certificate_chain_pem(&self) -> &[u8] {
        &self.client_certificate_chain_pem
    }

    /// Builds the one mutually authenticated peer endpoint for `address`.
    ///
    /// Every private caller — Oracle dispatch, query forwarding, Scribe tail
    /// discovery, and lifecycle control — resolves its channel here, so no peer
    /// role can reach a weaker or plaintext transport.
    ///
    /// # Errors
    ///
    /// Returns [`wyrd_tonic::transport::EndpointBuildError`] when the process
    /// Rustls provider conflicts or the address, trust root, or client identity
    /// is rejected by tonic.
    pub fn endpoint(
        &self,
        address: String,
    ) -> Result<wyrd_tonic::tonic::transport::Endpoint, wyrd_tonic::transport::EndpointBuildError>
    {
        use secrecy::ExposeSecret as _;
        wyrd_tonic::transport::mutually_authenticated_tls_endpoint(
            address,
            &self.ca_certificate_pem,
            self.server_name.clone(),
            &self.client_certificate_chain_pem,
            self.client_private_key_pem.expose_secret().as_bytes(),
        )
    }
}
