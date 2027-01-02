use futures::prelude::*;
use kanari_core::{DagVertex, DagVertexReference};
use kanari_rpc_api::FullBlockData;
use libp2p_identity::PeerId;
use serde::{Deserialize, Serialize};

pub const MAX_SYNC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Leave headroom for the sync response envelope and BCS collection metadata.
pub const MAX_DAG_SYNC_RESPONSE_BYTES: usize = 15 * 1024 * 1024;

fn default_sync_protocol_version() -> u16 {
    SYNC_PROTOCOL_VERSION
}

pub const SYNC_PROTOCOL_VERSION: u16 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRequestMsg {
    #[serde(default = "default_sync_protocol_version")]
    pub protocol_version: u16,
    pub request_id: u64,
    pub requester_peer_id: String,
    pub kind: SyncRequestKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncRequestKind {
    BlockHeight,
    FullBlock {
        height: u64,
    },
    FullBlockRange {
        start_height: u64,
        limit: usize,
    },
    CheckpointArtifactManifest {
        start_height: u64,
        limit: usize,
    },
    ObjectSnapshotArtifactManifest {
        height: Option<u64>,
        page_limit: usize,
    },
    CheckpointSignatures {
        start_height: u64,
        limit: usize,
    },
    DagVerticesThroughRound {
        round: u64,
        limit: usize,
    },
    StateSnapshot {
        height: Option<u64>,
    },
    ObjectSnapshot {
        owner: Option<String>,
        type_filter: Option<String>,
        cursor: Option<String>,
        limit: usize,
    },
    /// Submit a signed transaction (BCS bytes) to a peer/validator over RR (no gossipsub).
    SubmitTransaction {
        tx_bcs: Vec<u8>,
    },
    /// Push-like cert exchange: send local checkpoint signatures to peer.
    SubmitCheckpointSignatures {
        bundle: CheckpointSignatureBundle,
    },
    /// Push a locally produced DAG vertex to another authority.
    SubmitDagVertex {
        vertex: DagVertex,
    },
    /// Exchange the active security-policy fingerprint with authority peers.
    SecurityPolicy,
    /// Optional extension, appended so existing BCS enum discriminants stay stable.
    DagVerticesByReferences {
        references: Vec<DagVertexReference>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResponseMsg {
    #[serde(default = "default_sync_protocol_version")]
    pub protocol_version: u16,
    pub request_id: u64,
    pub requester_peer_id: String,
    pub kind: SyncResponseKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshotData {
    pub height: u64,
    pub state_root: String,
    pub checkpoint_hash: String,
    pub total_transactions: usize,
    /// Quorum signatures over checkpoint_hash for this height (authenticated proof).
    pub checkpoint_signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectSnapshotData {
    pub height: u64,
    pub state_root: String,
    pub checkpoint_hash: String,
    pub objects: Vec<kanari_rpc_api::ObjectInfo>,
    pub next_cursor: Option<String>,
    /// Deterministic digest over (height,state_root,cursor,object ids/versions/digests) for page integrity checks.
    pub page_digest: String,
    /// Quorum signatures over checkpoint_hash for this height (authenticated proof).
    pub checkpoint_signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointArtifactItem {
    pub height: u64,
    pub checkpoint_hash: String,
    pub state_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointArtifactManifest {
    pub start_height: u64,
    pub items: Vec<CheckpointArtifactItem>,
    pub manifest_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointSignatureBundle {
    pub height: u64,
    pub checkpoint_hash: String,
    pub signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectSnapshotArtifactManifest {
    pub height: u64,
    pub state_root: String,
    pub checkpoint_hash: String,
    pub expected_pages: u64,
    pub manifest_digest: String,
    /// Quorum signatures over checkpoint_hash for this height (authenticated proof).
    pub checkpoint_signatures: std::collections::BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncResponseKind {
    BlockHeight(Option<u64>),
    FullBlock(Option<FullBlockData>),
    FullBlockRange(Vec<FullBlockData>),
    CheckpointArtifactManifest(CheckpointArtifactManifest),
    ObjectSnapshotArtifactManifest(ObjectSnapshotArtifactManifest),
    CheckpointSignatures(Vec<CheckpointSignatureBundle>),
    DagVerticesThroughRound(Vec<DagVertex>),
    StateSnapshot(Option<StateSnapshotData>),
    ObjectSnapshot(ObjectSnapshotData),
    SubmitTransactionAck {
        accepted: bool,
        error: Option<String>,
    },
    SubmitCheckpointSignaturesAck {
        accepted: bool,
        error: Option<String>,
    },
    SubmitDagVertexAck {
        accepted: bool,
        error: Option<String>,
    },
    SecurityPolicy {
        digest: String,
    },
    Error(String),
    /// Optional extension, appended so existing BCS enum discriminants stay stable.
    DagVerticesByReferences(Vec<DagVertex>),
}

/// Dedicated request-response codec for node state sync (BCS framed by EOF).
#[derive(Debug, Clone)]
pub struct SyncCodec {
    request_size_maximum: u64,
    response_size_maximum: u64,
}

impl Default for SyncCodec {
    fn default() -> Self {
        Self {
            request_size_maximum: 2 * 1024 * 1024,
            response_size_maximum: MAX_SYNC_RESPONSE_BYTES as u64,
        }
    }
}

impl libp2p_request_response::Codec for SyncCodec {
    type Protocol = libp2p_swarm::StreamProtocol;
    type Request = SyncRequestMsg;
    type Response = SyncResponseMsg;

    async fn read_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> std::io::Result<Self::Request>
    where
        T: futures::AsyncRead + Unpin + Send,
    {
        let mut vec = Vec::new();
        io.take(self.request_size_maximum).read_to_end(&mut vec).await?;
        bcs::from_bytes(&vec).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> std::io::Result<Self::Response>
    where
        T: futures::AsyncRead + Unpin + Send,
    {
        let mut vec = Vec::new();
        io.take(self.response_size_maximum).read_to_end(&mut vec).await?;
        bcs::from_bytes(&vec).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        req: Self::Request,
    ) -> std::io::Result<()>
    where
        T: futures::AsyncWrite + Unpin + Send,
    {
        let data = bcs::to_bytes(&req)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        io.write_all(&data).await?;
        io.close().await?;
        Ok(())
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        resp: Self::Response,
    ) -> std::io::Result<()>
    where
        T: futures::AsyncWrite + Unpin + Send,
    {
        let response_size = bcs::serialized_size(&resp)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let response_size = u64::try_from(response_size)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        if response_size > self.response_size_maximum {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "sync response is {response_size} bytes, exceeds limit {}",
                    self.response_size_maximum
                ),
            ));
        }
        let data = bcs::to_bytes(&resp)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        io.write_all(&data).await?;
        io.close().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sync_codec_rejects_oversized_response_before_writing() {
        let mut codec = SyncCodec { request_size_maximum: 1, response_size_maximum: 1 };
        let mut output = futures::io::Cursor::new(Vec::new());
        let response = SyncResponseMsg {
            protocol_version: SYNC_PROTOCOL_VERSION,
            request_id: 1,
            requester_peer_id: "peer".to_string(),
            kind: SyncResponseKind::SecurityPolicy { digest: "0".repeat(64) },
        };

        let error = libp2p_request_response::Codec::write_response(
            &mut codec,
            &sync_protocol(),
            &mut output,
            response,
        )
        .await
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(output.into_inner().is_empty());
    }
}

pub fn sync_protocol() -> libp2p_swarm::StreamProtocol {
    libp2p_swarm::StreamProtocol::new("/kanari/sync/1")
}

#[derive(Debug)]
pub enum SyncCommand {
    SendRequest {
        peer: PeerId,
        request: SyncRequestMsg,
    },
    SendResponse {
        channel: libp2p_request_response::ResponseChannel<SyncResponseMsg>,
        response: SyncResponseMsg,
    },
}

#[derive(Debug)]
pub enum SyncInbound {
    Request {
        peer: PeerId,
        request: SyncRequestMsg,
        channel: libp2p_request_response::ResponseChannel<SyncResponseMsg>,
    },
    Response {
        peer: PeerId,
        response: SyncResponseMsg,
    },
    Failure {
        peer: PeerId,
        error: String,
    },
    PeerSeen {
        peer: PeerId,
    },
}
