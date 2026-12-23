//! Local hosts whose self-signed certificates a private test workspace
//! accepts (#621).

use serde::{Deserialize, Serialize};

/// Most hosts one workspace accepts at a time.
pub const MAX_CERTIFICATE_HOSTS: usize = 16;

/// The hosts, in the order they were added: names in lower case, addresses
/// as a URL shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateHosts {
    pub hosts: Vec<String>,
}
