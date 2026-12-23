//! The generated gRPC client talking to the real service without a socket.
//!
//! The generated client calls the generated server as a `tower` service, so a
//! request is encoded, routed, decoded, handled and answered exactly as it is
//! over TCP; only the connection is missing. The listener, the port and the
//! HTTP/2 connection are what the integration suite covers.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use foundryd::proto::foundry_client::FoundryClient;
use foundryd::proto::foundry_server::FoundryServer;
use foundryd::service::FoundryService;

/// A client whose requests go straight to the in-process service.
pub type Client = FoundryClient<FoundryServer<FoundryService>>;

/// The served services by address. A test reaches only an address it was given.
static SERVED: LazyLock<Mutex<HashMap<String, FoundryServer<FoundryService>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Serve `service` and return the address [`connect`] reaches it at.
pub fn serve(service: FoundryService) -> String {
    let mut served = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    let address = format!("in-process:{}", served.len());
    served.insert(address.clone(), FoundryServer::new(service));
    address
}

/// A client for the service at `address`.
pub fn connect(address: impl AsRef<str>) -> Client {
    let services = SERVED.lock().unwrap_or_else(PoisonError::into_inner);
    let server = services.get(address.as_ref()).expect("nothing is served at this address");
    FoundryClient::new(server.clone())
}
