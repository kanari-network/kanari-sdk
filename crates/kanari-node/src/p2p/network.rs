use anyhow::Result;
use libp2p_core::{Transport, upgrade};
use libp2p_dcutr as dcutr;
use libp2p_identify as identify;
use libp2p_identity::{Keypair, PeerId};
use libp2p_kad::{self as kad, store::MemoryStore};
use libp2p_noise as noise;
use libp2p_ping as ping;
use libp2p_relay as relay;
use libp2p_swarm::{NetworkBehaviour, Swarm};
use libp2p_tcp as tcp;
use libp2p_yamux as yamux;
use std::time::Duration;
use tracing::info;

use super::protocol::{SyncCodec, sync_protocol};

#[allow(unreachable_code)]
#[derive(NetworkBehaviour)]
#[behaviour(prelude = "libp2p_swarm::derive_prelude")]
pub struct KanariBehaviour {
    pub kademlia: kad::Behaviour<MemoryStore>,
    pub dcutr: dcutr::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub relay: relay::client::Behaviour,
    pub sync: libp2p_request_response::Behaviour<SyncCodec>,
}

pub struct P2PNetwork {
    pub swarm: Swarm<KanariBehaviour>,
}

impl P2PNetwork {
    pub fn new(keypair: Keypair, p2p_port: u16, enable_relay: bool) -> Result<Self> {
        let peer_id = PeerId::from(keypair.public());
        info!("Local peer id: {peer_id}");

        let noise_keys = noise::Config::new(&keypair)?;
        let yamux_config = yamux::Config::default();
        let tcp_transport = tcp::tokio::Transport::new(tcp::Config::default().nodelay(true))
            .upgrade(upgrade::Version::V1)
            .authenticate(noise_keys.clone())
            .multiplex(yamux_config.clone())
            .timeout(Duration::from_secs(20));

        let identify_config = identify::Config::new("/kanari/0.1.0".to_string(), keypair.public());

        let identify = identify::Behaviour::new(identify_config);

        let mut kad_config = kad::Config::default();
        kad_config.set_query_timeout(Duration::from_secs(60));
        let store = MemoryStore::new(peer_id);
        let kademlia = kad::Behaviour::with_config(peer_id, store, kad_config);
        let ping = ping::Behaviour::new(
            ping::Config::new()
                .with_interval(Duration::from_secs(15))
                .with_timeout(Duration::from_secs(20)),
        );
        let sync = libp2p_request_response::Behaviour::new(
            [(sync_protocol(), libp2p_request_response::ProtocolSupport::Full)],
            libp2p_request_response::Config::default(),
        );

        let (swarm, listen_addr) = if enable_relay {
            let (relay_transport, relay_client) = relay::client::new(peer_id);
            let relay_transport = relay_transport
                .upgrade(upgrade::Version::V1)
                .authenticate(noise_keys)
                .multiplex(yamux_config)
                .timeout(Duration::from_secs(20));
            let transport = tcp_transport
                .or_transport(relay_transport)
                .map(|either, _| match either {
                    futures::future::Either::Left((peer_id, muxer)) => {
                        (peer_id, libp2p_core::muxing::StreamMuxerBox::new(muxer))
                    }
                    futures::future::Either::Right((peer_id, muxer)) => {
                        (peer_id, libp2p_core::muxing::StreamMuxerBox::new(muxer))
                    }
                })
                .boxed();
            let behaviour = KanariBehaviour {
                kademlia,
                dcutr: dcutr::Behaviour::new(peer_id),
                identify,
                ping,
                relay: relay_client,
                sync,
            };
            let mut swarm = Swarm::new(
                transport,
                behaviour,
                peer_id,
                libp2p_swarm::Config::with_tokio_executor()
                    .with_idle_connection_timeout(Duration::from_secs(300)),
            );
            swarm.listen_on(format!("/ip4/0.0.0.0/tcp/{p2p_port}").parse()?)?;
            (swarm, format!("/ip4/0.0.0.0/tcp/{p2p_port}"))
        } else {
            let (_relay_transport, relay_client) = relay::client::new(peer_id);
            let transport = tcp_transport.boxed();
            let behaviour = KanariBehaviour {
                kademlia,
                dcutr: dcutr::Behaviour::new(peer_id),
                identify,
                ping,
                relay: relay_client,
                sync,
            };
            let mut swarm = Swarm::new(
                transport,
                behaviour,
                peer_id,
                libp2p_swarm::Config::with_tokio_executor()
                    .with_idle_connection_timeout(Duration::from_secs(300)),
            );
            let listen_addr = format!("/ip4/0.0.0.0/tcp/{p2p_port}");
            swarm.listen_on(listen_addr.parse()?)?;
            (swarm, listen_addr)
        };

        info!("P2P listening on {listen_addr}");
        Ok(Self { swarm })
    }
}
