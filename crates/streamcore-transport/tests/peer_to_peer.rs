//! Peer-to-peer tuning on Apple platforms: with `SO_RECV_ANYIF` on every socket,
//! pairing, both session transports and a QUIC rebind still work, dialed at a
//! link-local address whose zone is an interface name, as a resolver gives it.
//! The loopback interface stands in for the peer-to-peer one, which needs two
//! devices. Its own test binary: the tuning is process-wide.
#![cfg(target_vendor = "apple")]

use std::{net::SocketAddr, sync::Arc, time::Duration};
use streamcore_transport::{
    channel::{ChannelPath, ChannelTransport, SessionOptions, connect_secure, listen_secure},
    identity::PeerIdentity,
    pairing_transport::{listen_pairing, pair_with_host},
    tuning::{TransportTuning, set_transport_tuning},
};

/// `fe80::1` on the loopback interface, which Apple platforms configure, with
/// the port of a listener bound to `[::]`.
fn link_local(listener_address: &str) -> String {
    let port = listener_address.parse::<SocketAddr>().unwrap().port();
    format!("[fe80::1%lo0]:{port}")
}

#[tokio::test]
async fn pairing_and_sessions_work_over_a_scoped_link_local_address() {
    set_transport_tuning(TransportTuning {
        peer_to_peer: true,
        ..TransportTuning::default()
    });
    let host = Arc::new(PeerIdentity::generate().unwrap());
    let client = Arc::new(PeerIdentity::generate().unwrap());

    let service = listen_pairing("[::]:0".into(), host.clone()).await.unwrap();
    let pairing = tokio::spawn(pair_with_host(
        vec![link_local(&service.address())],
        client.clone(),
        service.display_code().unwrap(),
        Some(host.fingerprint()),
        streamcore_transport::OperationCancellation::new(),
    ));
    let pending = tokio::time::timeout(Duration::from_secs(5), service.next_verified())
        .await
        .unwrap()
        .unwrap();
    pending.confirm_persisted().await.unwrap();
    service.close();
    let pin = pairing.await.unwrap().unwrap();
    assert_eq!(pin, host.certificate());

    for transport in [ChannelTransport::Quic, ChannelTransport::TlsTcp] {
        let options = SessionOptions {
            capabilities: vec!["probe.v1".into()],
            required: vec![],
        };
        let listener = listen_secure(
            "[::]:0".into(),
            host.clone(),
            vec![pending.peer_certificate()],
            options.clone(),
        )
        .await
        .unwrap();
        let accepting = listener.clone();
        let server = tokio::spawn(async move { accepting.accept().await.unwrap() });
        let connected = connect_secure(
            client.clone(),
            pin.clone(),
            vec![ChannelPath {
                address: link_local(&listener.address()),
                transport,
                delay_ms: 0,
            }],
            options,
            streamcore_transport::OperationCancellation::new(),
        )
        .await
        .unwrap();
        let server = server.await.unwrap();
        connected.send(b"over link-local".to_vec()).await.unwrap();
        assert_eq!(server.receive().await.unwrap(), b"over link-local");
        if transport == ChannelTransport::Quic {
            // A path change onto a new socket, which gets the option too.
            connected.rebind("[::]:0".into()).await.unwrap();
            connected.send(b"after rebind".to_vec()).await.unwrap();
            assert_eq!(server.receive().await.unwrap(), b"after rebind");
            server.send(b"reply".to_vec()).await.unwrap();
            assert_eq!(connected.receive().await.unwrap(), b"reply");
        }
        connected.close();
        server.close();
        listener.close();
    }
}
