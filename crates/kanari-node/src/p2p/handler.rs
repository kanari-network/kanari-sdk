use futures::StreamExt;
use libp2p_core::Multiaddr;
use libp2p_dcutr as dcutr;
use libp2p_identify as identify;
use libp2p_relay as relay;
use libp2p_swarm::SwarmEvent;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::network::{KanariBehaviourEvent, P2PNetwork};
use super::protocol::{SyncCommand, SyncInbound};

pub struct P2PEventHandler {
    network: P2PNetwork,
    sync_cmd_rx: Option<mpsc::Receiver<SyncCommand>>,
    sync_in_tx: Option<mpsc::Sender<SyncInbound>>,
    peer_store: Option<Arc<tokio::sync::Mutex<crate::peer_store::PeerStore>>>,
}

impl P2PEventHandler {
    pub fn new(network: P2PNetwork) -> Self {
        Self { network, sync_cmd_rx: None, sync_in_tx: None, peer_store: None }
    }

    pub fn with_sync(
        mut self,
        cmd_rx: mpsc::Receiver<SyncCommand>,
        in_tx: mpsc::Sender<SyncInbound>,
    ) -> Self {
        self.sync_cmd_rx = Some(cmd_rx);
        self.sync_in_tx = Some(in_tx);
        self
    }

    pub fn with_peer_store(
        mut self,
        peer_store: Arc<tokio::sync::Mutex<crate::peer_store::PeerStore>>,
    ) -> Self {
        self.peer_store = Some(peer_store);
        self
    }

    pub async fn run(&mut self) {
        let mut sync_cmd_rx = self.sync_cmd_rx.take();
        let mut connected_peers = HashSet::new();
        let mut peer_store_save = tokio::time::interval(Duration::from_secs(60));
        let mut maintenance = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = peer_store_save.tick() => {
                    if let Some(ref store) = self.peer_store {
                        let store = store.lock().await;
                        if let Err(e) = store.save() { warn!("[P2P] Failed to save peer store: {e}"); }
                    }
                }
                _ = maintenance.tick() => {
                    let connected = self.network.swarm.connected_peers().count();
                    debug!("[P2P] connected_peers={connected}");
                }
                Some(cmd) = async {
                    match &mut sync_cmd_rx { Some(rx) => rx.recv().await, None => std::future::pending().await }
                } => {
                    match cmd {
                        SyncCommand::SendRequest { peer, request } => {
                            let _ = self.network.swarm.behaviour_mut().sync.send_request(&peer, request);
                        }
                        SyncCommand::SendResponse { channel, response } => {
                            let _ = self.network.swarm.behaviour_mut().sync.send_response(channel, response);
                        }
                    }
                }
                event = self.network.swarm.select_next_some() => {
                    match &event {
                        SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                            const MAX_CONNECTED_SYNC_PEERS: usize = 64;
                            if connected_peers.len() >= MAX_CONNECTED_SYNC_PEERS
                                && !connected_peers.contains(peer_id)
                            {
                                warn!(
                                    security_event = "connection_limit_reached",
                                    peer = %peer_id,
                                    limit = MAX_CONNECTED_SYNC_PEERS,
                                    "Rejecting inbound peer connection over connection limit"
                                );
                                let _ = self.network.swarm.disconnect_peer_id(*peer_id);
                                continue;
                            }
                            connected_peers.insert(*peer_id);
                        }
                        SwarmEvent::ConnectionClosed { peer_id, .. } => {
                            connected_peers.remove(peer_id);
                        }
                        _ => {}
                    }
                    self.handle_swarm_event(event).await;
                }
            }
        }
    }

    async fn handle_swarm_event(&mut self, event: SwarmEvent<KanariBehaviourEvent>) {
        match event {
            SwarmEvent::NewListenAddr { address, .. } => info!("[P2P] Listening on {address}"),
            SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                self.network.swarm.behaviour_mut().kademlia.add_address(
                    &peer_id,
                    match "/ip4/127.0.0.1/tcp/0".parse::<Multiaddr>() {
                        Ok(address) => address,
                        Err(error) => {
                            warn!(
                                security_event = "invalid_internal_multiaddr",
                                %error,
                                "Skipping invalid internal Kademlia address"
                            );
                            return;
                        }
                    },
                );
                info!("[P2P] Connected to {peer_id}");
                if let Some(tx) = &self.sync_in_tx {
                    let _ = tx.send(SyncInbound::PeerSeen { peer: peer_id }).await;
                }
            }
            SwarmEvent::Behaviour(KanariBehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            })) => {
                let listen_addrs = info.listen_addrs.clone();
                for addr in &listen_addrs {
                    self.network.swarm.behaviour_mut().kademlia.add_address(&peer_id, addr.clone());
                }
                if let Some(ref store) = self.peer_store {
                    let mut store = store.lock().await;
                    let _ = store.add_peer(peer_id, listen_addrs);
                }
            }
            SwarmEvent::Behaviour(KanariBehaviourEvent::Sync(ev)) => {
                let Some(tx) = &self.sync_in_tx else {
                    return;
                };
                match ev {
                    libp2p_request_response::Event::Message { peer, message, .. } => {
                        match message {
                            libp2p_request_response::Message::Request {
                                request, channel, ..
                            } => {
                                let _ =
                                    tx.send(SyncInbound::Request { peer, request, channel }).await;
                            }
                            libp2p_request_response::Message::Response { response, .. } => {
                                let _ = tx.send(SyncInbound::Response { peer, response }).await;
                            }
                        }
                    }
                    libp2p_request_response::Event::OutboundFailure { peer, error, .. } => {
                        let _ =
                            tx.send(SyncInbound::Failure { peer, error: error.to_string() }).await;
                    }
                    libp2p_request_response::Event::InboundFailure { peer, error, .. } => {
                        let _ =
                            tx.send(SyncInbound::Failure { peer, error: error.to_string() }).await;
                    }
                    _ => {}
                }
            }
            SwarmEvent::Behaviour(KanariBehaviourEvent::Dcutr(dcutr::Event {
                remote_peer_id,
                result,
            })) => {
                debug!("[P2P] DCUtR with {remote_peer_id}: {result:?}");
            }
            SwarmEvent::Behaviour(KanariBehaviourEvent::Relay(
                relay::client::Event::ReservationReqAccepted { .. },
            )) => {
                info!("[P2P] Relay reservation accepted");
            }
            _ => {}
        }
    }
}
