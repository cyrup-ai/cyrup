//! The start of a connection, before it is known which protocol version it speaks.
//!
//! The router of the SDK hands the connection to one agent at the first frame, and it goes to the v1
//! agent when that frame is not a good `initialize`. A client that made a mistake, and then asks for v2,
//! would get v1. So nothing but a good `initialize` gets as far as the router.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::{
    Agent, Channel, Client, ConnectTo, ConnectionDriver, Error, RawJsonRpcMessage,
    RawJsonRpcParams, RawJsonRpcRequest, TransportFrame,
};
use futures::StreamExt as _;

/// A client whose first request is a good `initialize`. See the [module docs](self).
pub struct Handshake<T>(pub T);

impl<T: ConnectTo<Agent>> ConnectTo<Agent> for Handshake<T> {
    async fn connect_to(self, agent: impl ConnectTo<Client>) -> Result<(), Error> {
        let (channel, driver) = self.into_channel_and_future();
        let agent = agent.connect_to(channel);
        match driver {
            Some(driver) => futures::try_join!(driver, agent).map(|_| ()),
            None => agent.await,
        }
    }

    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        let (Channel { mut rx, tx, .. }, driver) = self.0.into_channel_and_future();
        let (good, agent) = Channel::duplex();
        let answers = tx.clone();
        tokio::spawn(async move {
            let mut has_started = false;
            while let Some(frame) = rx.next().await {
                if !has_started && let TransportFrame::Single(message) = &frame {
                    let RawJsonRpcMessage::Request(request) = message else {
                        continue;
                    };
                    if let Err(error) = check(request) {
                        let answer = RawJsonRpcMessage::response(request.id.clone(), Err(error));
                        let _ = answers.unbounded_send(TransportFrame::Single(answer));
                        continue;
                    }
                    has_started = true;
                }
                if good.tx.unbounded_send(frame).is_err() {
                    break;
                }
            }
        });
        (Channel::new(agent.rx, tx), driver)
    }
}

/// Whether `request` can start the connection.
fn check(request: &RawJsonRpcRequest) -> Result<(), Error> {
    if &*request.method != "initialize" {
        return Err(Error::invalid_request().data("The first request must be initialize"));
    }
    let version = match &request.params {
        Some(RawJsonRpcParams::Object(params)) => params.get("protocolVersion"),
        _ => None,
    };
    let version = version.and_then(|version| serde_json::from_value(version.clone()).ok());
    let Some(version) = version else {
        return Err(Error::invalid_params().data("protocolVersion must be a number"));
    };
    if version < ProtocolVersion::V1 {
        let supported = [ProtocolVersion::V1, ProtocolVersion::V2];
        return Err(v2::Error::unsupported_protocol_version(version, &supported).into());
    }
    Ok(())
}
