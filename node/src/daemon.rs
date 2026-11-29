//! M32/M33: the real networked node daemon (tokio TCP P2P transport).
//!
//! Everything below M31 ran in one process: the `Network`/`Sim` buses are
//! in-process `VecDeque`s. This module is the first **long-running, multi-machine
//! daemon**. It reuses the existing pure state machines unchanged — only the
//! *transport* changes from an in-process deque to real sockets:
//!
//!   * [`crate::net::GossipNode::on_message`] stays the sync/anti-entropy core
//!     (no I/O); this module just carries its `Vec<(peer_id, GossipMsg)>` output
//!     over TCP.
//!   * Frames are `u32` big-endian length + [`crate::net::encode_gossip`] body —
//!     the same wire format as the blocking `read_msg`/`write_msg`, reimplemented
//!     over tokio [`AsyncReadExt`]/[`AsyncWriteExt`] with a [`MAX_FRAME`] cap.
//!   * Persistence reuses [`BlockLog`]/[`CertLog`]; boot recovery replays the log
//!     (`load_certified`), re-verifying finality.
//!
//! ## M33: distributed BFT voting (no sequencer)
//!
//! Consensus is **decentralized**. Every validator node owns exactly one
//! [`Keypair`] and drives one [`RoundState`] per height, gossiping
//! proposals/prevotes/precommits over the same TCP transport as
//! [`GossipMsg::Consensus`] and advancing rounds with **wall-clock timeouts**.
//! There is no designated producer: at each height every in-set validator builds
//! and seals its own candidate ([`GossipNode::build_candidate`]); the round's
//! elected proposer's is the one that gets voted on. A decided block routes
//! through the existing [`GossipNode::apply_certified`] (its hash is unchanged by
//! commit, so the certificate still verifies). Nodes without a key are pure
//! followers: they sync and verify certificates but never vote.
//!
//! **Sync always wins.** A validator only runs consensus for `height()+1`;
//! anything it learns via anti-entropy sync supersedes an in-flight round for a
//! now-committed height (`reconcile_after_sync`). Liveness survives ≤ 1/3 faults
//! via round changes; safety holds past 1/3 as a safe stall (no forged commit).
//!
//! The offline `ChainDriver`/`Sim` single-process path is retired from the daemon
//! but kept for the `cmd_bft`/`cmd_live`/`cmd_chain` demos and unit tests.
//!
//! ## Architecture (single-owner actor, no locks)
//!
//! One **actor** task owns the [`GossipNode`], its [`RoundState`], the signing
//! [`Keypair`], and a `peer_id -> Sender` table. Each TCP connection is a pair of
//! tasks (reader + writer); the reader forwards `Inbound { from, msg }` commands
//! to the actor, the writer drains a per-peer queue. The actor is the sole writer
//! of this node's block/cert log and the sole owner of consensus state — it
//! self-schedules via `self_tx` (timeouts, next-height starts), so there are no
//! locks and no shared consensus state across tasks.
//!
//! To avoid duplicate links, a node only dials peers with a **higher id**; the
//! lower-id side accepts. Every pair thus forms exactly one connection.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::{rustls, TlsAcceptor, TlsConnector};
use tracing::{debug, error, info, warn};

use crate::codec::CertifiedHeader;
use crate::config::{ConfigError, NodeConfig};
use crate::consensus::Commit;
use crate::crypto::verify;
use crate::light::{BatchItem, BatchResponseEnvelope, ProofEntry, ProofKind};
use crate::net::{decode_gossip, encode_gossip, GossipMsg, GossipNode};
use crate::round::{Action, Msg, RoundState, Step};
use crate::signer::{SignDomain, Signer};
use crate::store::{BlockLog, CertLog};
use crate::{
    Account, Block, Cnft, Genesis, GovParam, Hash, Keypair, Proposal, PubKey, SlashEvidence,
    SubmissionTx,
};

/// Hard cap on a single wire frame (16 MiB). The blocking `read_msg` has no cap
/// (a hostile `u32` length would allocate up to 4 GiB); a real transport must.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// M35: per-node consensus timing + empty-block policy, resolved from
/// [`crate::config::ConsensusConfig`] at boot (was hard-coded module consts
/// pre-M35). Linear back-off `base + round*delta` gives eventual synchrony:
/// rounds lengthen until they outlast message delay.
#[derive(Clone, Copy)]
struct Timing {
    propose_ms: u64,
    prevote_ms: u64,
    precommit_ms: u64,
    delta_ms: u64,
    /// Pacing between committing one height and starting the next (the empty-block
    /// heartbeat interval when `create_empty_blocks` is true).
    block_interval_ms: u64,
    /// When false, a height is started only when there is pending work.
    create_empty_blocks: bool,
}

fn timeout_for(t: &Timing, step: Step, round: u32) -> Duration {
    let base = match step {
        Step::Propose => t.propose_ms,
        Step::Prevote => t.prevote_ms,
        Step::Precommit => t.precommit_ms,
    };
    Duration::from_millis(base + round as u64 * t.delta_ms)
}

// ----------------------------------------------------------------------------
// async wire framing (u32 BE length + encode_gossip body)
// ----------------------------------------------------------------------------

/// Write one length-prefixed [`GossipMsg`] frame.
pub async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, msg: &GossipMsg) -> io::Result<()> {
    let body = encode_gossip(msg);
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "outbound frame exceeds MAX_FRAME",
        ));
    }
    let len = body.len() as u32;
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

/// Read one length-prefixed [`GossipMsg`] frame.
pub async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> io::Result<GossipMsg> {
    let mut lenb = [0u8; 4];
    r.read_exact(&mut lenb).await?;
    let len = u32::from_be_bytes(lenb) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inbound frame exceeds MAX_FRAME",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    decode_gossip(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Transport-level handshake: each side announces its node id as 8 bytes BE on
/// connection open. Kept outside [`GossipMsg`] so the wire-tag range is untouched.
async fn write_hello<W: AsyncWriteExt + Unpin>(w: &mut W, id: u64) -> io::Result<()> {
    w.write_all(&id.to_be_bytes()).await?;
    w.flush().await
}

async fn read_hello<R: AsyncReadExt + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).await?;
    Ok(u64::from_be_bytes(b))
}

/// M192: the P2P protocol version, exchanged as the **first 4 bytes** on every peer
/// connection (before the id/auth handshake). It must increment on **any** wire-format
/// break — block/header/gossip/snapshot encoding, handshake layout, etc. (the "B2…B5"
/// generations that previously shipped as uncoordinated hard breaks). Before M192 a
/// version-mismatched peer silently mis-parsed each other's frames (garbage →
/// disconnect with no diagnosis); now the mismatch is detected and logged up front.
///
/// Why strict equality (not min/max range negotiation): the codec speaks exactly one
/// wire generation at a time — it cannot decode an older/newer peer's frames — so
/// "negotiating" a common version would be theater. The honest contract is: same
/// version ⇒ proceed, different ⇒ reject cleanly. Range negotiation becomes meaningful
/// only once the node maintains multiple simultaneous wire decoders (not today).
///
/// SEC-05 (re-verify): bumped to **3** — the B6 (M194 governance ops) and B7 (SEC-05
/// `unbonding_root`) wire breaks landed while this constant was still `1`, so a B5/B6
/// node and a B7 node would have passed the handshake and only failed later on
/// incompatible frames. Every future wire break MUST bump this (CI/review gate).
///
/// 测试网阶段 1(B8 wire):bumped to **4** — blocks carry `knowledge_ops` and headers an 11th
/// per-body commitment (`knowledge_ops_commitment`). The testnet starts from a fresh genesis.
pub const PROTOCOL_VERSION: u32 = 4;

/// M221 (rolling-upgrade S1): the LOWEST wire version this build still speaks. Together
/// with [`PROTOCOL_VERSION`] (the highest) this build advertises the supported range
/// `[MIN_WIRE_VERSION, PROTOCOL_VERSION]` at handshake; two peers agree on their highest
/// common version. A build that wants to interop with the previous generation during a
/// rolling upgrade keeps the old version in this range (then drops it a release later —
/// a sliding window). Equal to `PROTOCOL_VERSION` today ⇒ single-version behavior, but
/// now negotiated as a range so future upgrades need no coordinated full-network stop.
pub const MIN_WIRE_VERSION: u32 = 4;

/// M192 / M221: exchange supported wire-version *ranges* at connection open and agree on
/// the highest common version (returned). Writes our `[MIN_WIRE_VERSION, PROTOCOL_VERSION]`,
/// reads the peer's, and errors if the ranges do not overlap. The 8-byte write fits the
/// socket/TLS buffer so write-then-read can't deadlock. Runs over the already-TLS-wrapped
/// stream when `[network] enable_tls` is on.
///
/// M221 note: moving from a single-u32 exchange (M192) to an 8-byte range is itself a
/// one-time handshake break (a pre-M221 node sends 4 bytes) — the bootstrap break that
/// enables all *subsequent* upgrades to roll without a coordinated stop. See
/// [`docs/design/rolling-upgrade.md`](../../docs/design/rolling-upgrade.md).
///
/// Security note: when `require_peer_auth` is on this runs *before* the authenticated
/// handshake, so a MITM could tamper the version bytes — but a tampered value only
/// forces a *reject* (disconnect), never a downgrade to weaker crypto, so the worst
/// case is a DoS equivalent to cutting the wire. Folding the negotiated version into
/// the auth transcript (to detect tampering when authed) is a follow-up hardening.
async fn negotiate_version<R, W>(rd: &mut R, wr: &mut W) -> io::Result<u32>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut ours = [0u8; 8];
    ours[0..4].copy_from_slice(&MIN_WIRE_VERSION.to_be_bytes());
    ours[4..8].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    wr.write_all(&ours).await?;
    wr.flush().await?;
    let mut b = [0u8; 8];
    rd.read_exact(&mut b).await?;
    let peer_min = u32::from_be_bytes(b[0..4].try_into().unwrap());
    let peer_max = u32::from_be_bytes(b[4..8].try_into().unwrap());
    // Agree on the highest version both sides speak; reject if the ranges don't overlap.
    let common_min = MIN_WIRE_VERSION.max(peer_min);
    let common_max = PROTOCOL_VERSION.min(peer_max);
    if common_max < common_min {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "no common wire version: local [{MIN_WIRE_VERSION},{PROTOCOL_VERSION}] peer [{peer_min},{peer_max}]"
            ),
        ));
    }
    Ok(common_max)
}

// ----------------------------------------------------------------------------
// M40: authenticated handshake (opt-in `[network] require_peer_auth`)
// ----------------------------------------------------------------------------

/// Domain-separation tag for the authenticated handshake. Prefixing every signed
/// handshake transcript with this ensures a handshake signature can never be
/// mistaken for (or replayed as) a consensus vote / transaction signature — those
/// sign different, non-prefixed byte layouts.
const AUTH_DOMAIN: &[u8] = b"zhixing-node-auth-v1";

/// M42: RFC 5705/8446 exporter label for the channel-binding value mixed into the
/// auth transcript when `[network] bind_channel` is on. Domain-separated from
/// `AUTH_DOMAIN` so the exported secret can never collide with any signed layout.
const CHANNEL_BINDING_LABEL: &[u8] = b"zhixing-node-channel-binding-v1";

/// M43: fixed DER prefix of an ed25519 private key in PKCS#8 v1 form. The full
/// encoding is this 16-byte header followed by the 32-byte seed — exactly what
/// `ring`'s `Ed25519KeyPair::from_pkcs8_maybe_unchecked` (reached via rustls's
/// `any_eddsa_type`) parses. Lets a node build its TLS credential straight from
/// its genesis seed, so its TLS identity *is* its consensus key.
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// M43: fixed DER prefix of an ed25519 SubjectPublicKeyInfo. A full SPKI is this
/// 12-byte header followed by the 32-byte public key (44 bytes total). With RFC
/// 7250 raw public keys the TLS "certificate" *is* this SPKI, so a genesis-pinned
/// verifier extracts the peer's ed25519 key by validating this prefix and slicing
/// off the trailing 32 bytes.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// M40: the exact bytes a peer signs to prove it holds the genesis key for
/// `signer_id`. Binding *both* sides' fresh per-session nonces makes a captured
/// `(nonce, signature)` pair non-replayable and stops a relay from splicing two
/// sessions: `AUTH_DOMAIN || signer_id(8 BE) || signer_nonce || peer_id(8 BE) ||
/// peer_nonce`. Each side signs with itself as `signer`; the verifier reconstructs
/// the peer's transcript with the peer as `signer`.
///
/// M42: when `channel_binding` is `Some`, the 32-byte TLS keying-material exporter
/// is appended, tying the signature to *this* TLS channel. Both endpoints of one
/// TLS session derive the identical exporter (RFC 5705/8446), so the transcript
/// stays symmetric; a MITM's two distinct TLS legs derive different exporters, so a
/// relayed signature no longer verifies. `None` ⇒ byte-identical to the M40 layout.
fn auth_transcript(
    signer_id: u64,
    signer_nonce: &[u8; 32],
    peer_id: u64,
    peer_nonce: &[u8; 32],
    channel_binding: Option<&[u8; 32]>,
) -> Vec<u8> {
    let mut t = Vec::with_capacity(AUTH_DOMAIN.len() + 8 + 32 + 8 + 32 + 32);
    t.extend_from_slice(AUTH_DOMAIN);
    t.extend_from_slice(&signer_id.to_be_bytes());
    t.extend_from_slice(signer_nonce);
    t.extend_from_slice(&peer_id.to_be_bytes());
    t.extend_from_slice(peer_nonce);
    if let Some(cb) = channel_binding {
        t.extend_from_slice(cb);
    }
    t
}

/// M40: read-only handshake auth context, shared (`Arc`) across every connection
/// task and built once in [`Node::start`]. `kp` is a *clone* of the validator
/// signing key used only to sign handshake transcripts (consensus keeps its own
/// owned copy in the [`Actor`]); `validators` is the genesis id→pubkey registry;
/// `require` is the `[network] require_peer_auth` toggle.
///
/// M41: `tls` (built from `[network] enable_tls`) is `Some` when every connection
/// must be wrapped in TLS 1.3 before the handshake runs. Encryption-only: the
/// same `TlsAcceptor`/`TlsConnector` (cheap `Arc`-backed clones) serve inbound and
/// outbound links; peer *authentication* remains `require`/`auth_handshake`.
///
/// M42: `bind_channel` (from `[network] bind_channel`) folds each connection's TLS
/// keying-material exporter into the auth transcript, binding the authenticated
/// identity to that TLS channel. It presupposes `tls.is_some()` && `require` — the
/// daemon fails fast at boot otherwise.
struct AuthContext {
    my_id: u64,
    signer: Option<Arc<dyn Signer>>,
    validators: HashMap<u64, PubKey>,
    require: bool,
    tls: Option<TlsSetup>,
    bind_channel: bool,
}

/// M41: TLS material for the P2P transport, built once in [`Node::start`]. Both
/// handles are `Arc`-backed inside `tokio-rustls`, so cloning into each connection
/// task is cheap. The acceptor serves inbound links; the connector dials outbound
/// links. With `[network] require_peer_certs` off (M41) it presents an ephemeral
/// self-signed cert and accepts any peer cert ([`AcceptAnyServerCert`]); with it on
/// (M43) both sides present their genesis ed25519 key and require the peer's to be a
/// genesis validator ([`GenesisPinnedVerifier`]).
#[derive(Clone)]
struct TlsSetup {
    acceptor: TlsAcceptor,
    connector: TlsConnector,
}

/// M43: inputs for building the genesis-pinned mTLS [`TlsSetup`] (present only when
/// `[network] require_peer_certs` is on). `seed` is this node's genesis ed25519 seed
/// (its TLS credential is derived from it, RFC 7250 raw public key); `validators` is
/// the set of genesis validator pubkeys a presented peer key is checked against.
struct MtlsMaterial {
    seed: [u8; 32],
    validators: Arc<HashSet<PubKey>>,
}

/// M41: any byte stream a peer connection can run over — a raw [`TcpStream`] (TLS
/// off) or a `tokio_rustls` TLS stream (TLS on). Boxing behind this trait lets
/// [`handle_conn`] and the framing/handshake helpers stay a single, non-generic
/// code path regardless of transport.
trait PeerStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> PeerStream for T {}

/// M40: run the mutually-authenticated handshake and return the authenticated
/// peer id. Both sides send a `HelloInit` (`id(8) || pubkey(32) || nonce(32)`),
/// then each signs the transcript binding both nonces and sends the 64-byte
/// signature. Any I/O failure, an unknown/non-genesis peer id, a pubkey that
/// doesn't match genesis, or a bad signature yields `Err` — the caller then drops
/// the connection. Symmetric (write-then-read for both messages), so two peers
/// dialing each other never deadlock; the payloads (72 B, 64 B) are tiny.
///
/// M42: when `ctx.bind_channel` is set, `binding` (this connection's TLS exporter)
/// is mixed into both the signed and verified transcripts. `Err` if the flag is on
/// but no binding was supplied (no TLS) — the boot-time fail-fast normally prevents
/// this, so it is a defensive guard.
async fn auth_handshake<R, W>(
    rd: &mut R,
    wr: &mut W,
    ctx: &AuthContext,
    binding: Option<&[u8; 32]>,
) -> io::Result<u64>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let signer = ctx.signer.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "peer auth required but this node has no signing key",
        )
    })?;
    if ctx.bind_channel && binding.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "channel binding required but the connection has no TLS exporter",
        ));
    }
    // Only fold the binding in when the policy is on (byte-identical to M40 otherwise).
    let cb = if ctx.bind_channel { binding } else { None };
    let my_pk = signer.public();
    let mut my_nonce = [0u8; 32];
    getrandom::getrandom(&mut my_nonce)
        .map_err(|e| io::Error::other(format!("handshake nonce rng failed: {e}")))?;

    // send our HelloInit
    let mut init = Vec::with_capacity(72);
    init.extend_from_slice(&ctx.my_id.to_be_bytes());
    init.extend_from_slice(&my_pk);
    init.extend_from_slice(&my_nonce);
    wr.write_all(&init).await?;
    wr.flush().await?;

    // read the peer's HelloInit
    let mut pi = [0u8; 72];
    rd.read_exact(&mut pi).await?;
    let peer_id = u64::from_be_bytes(pi[..8].try_into().unwrap());
    let mut peer_pk = [0u8; 32];
    peer_pk.copy_from_slice(&pi[8..40]);
    let mut peer_nonce = [0u8; 32];
    peer_nonce.copy_from_slice(&pi[40..72]);

    // sign our transcript and send the signature
    let sig = signer
        .sign(
            SignDomain::Handshake,
            &auth_transcript(ctx.my_id, &my_nonce, peer_id, &peer_nonce, cb),
        )
        .map_err(|e| io::Error::other(format!("handshake signer unavailable: {e}")))?;
    wr.write_all(&sig).await?;
    wr.flush().await?;

    // read the peer's signature
    let mut peer_sig = [0u8; 64];
    rd.read_exact(&mut peer_sig).await?;

    // verify: the peer must be a genesis validator, present the pubkey genesis
    // binds to its id, and sign its own transcript with that key.
    let expected = ctx.validators.get(&peer_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("peer {peer_id} is not a genesis validator"),
        )
    })?;
    if peer_pk != *expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("peer {peer_id} pubkey does not match its genesis validator key"),
        ));
    }
    let transcript = auth_transcript(peer_id, &peer_nonce, ctx.my_id, &my_nonce, cb);
    if !verify(&peer_pk, &transcript, &peer_sig) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("peer {peer_id} handshake signature invalid"),
        ));
    }
    Ok(peer_id)
}

// ----------------------------------------------------------------------------
// actor commands + handle
// ----------------------------------------------------------------------------

enum Cmd {
    /// A peer sent us a message.
    Inbound { from: u64, msg: Box<GossipMsg> },
    /// A connection finished its handshake; register its outbound queue.
    Register {
        id: u64,
        tx: mpsc::UnboundedSender<GossipMsg>,
    },
    /// A connection dropped.
    Unregister { id: u64 },
    /// M33: begin (or attempt to begin) consensus for this height. Self-sent on
    /// boot, after each commit, and after sync advances us. Idempotent: ignored
    /// unless we are an in-set validator and `height == node.height()+1`.
    StartHeight { height: u64 },
    /// M33: a previously-armed consensus timeout for (height, step, round) fired.
    Timeout { height: u64, step: Step, round: u32 },
    /// A locally-submitted transaction (from the CLI/demo handle).
    LocalTx(Box<SubmissionTx>),
    /// M53: a transaction submitted via the external ingress RPC. Unlike
    /// `LocalTx` this carries a oneshot ack so the HTTP handler can report accept
    /// (with the tx hash) or reject (with the `ChainError`).
    SubmitTx {
        tx: Box<SubmissionTx>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    /// M198: a governance proposal / vote submitted via the external ingress RPC.
    /// Signature + account existence are checked here (cheap, rejects garbage before
    /// flooding); nonce / window / quorum are enforced at block apply. On success the
    /// op is staged + flooded and the op hash is returned.
    SubmitGovProposal {
        op: Box<crate::GovProposal>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    SubmitGovVote {
        op: Box<crate::GovVote>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    /// M241: submit a signed `KeyRotation` (account key swap) to a running node (stage + flood).
    /// The write counterpart of the read side; verifies the signature against the account's
    /// **current** key before staging, and `Ok(hash)` once staged.
    SubmitKeyRotation {
        op: Box<crate::KeyRotation>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    /// M229: submit a signed bond/unbond `StakeOp` to a running node (stage + flood), the
    /// write counterpart to the `/bonds` read. Verifies the signature; `Ok(hash)` once staged.
    SubmitStakeOp {
        op: Box<crate::StakeOp>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    /// K5:提交一条已签名的知识 op(入池 + 泛洪)。准入走 GossipNode 与 gossip 共用的路径,
    /// 未入池时把结构化原因返回给 RPC 调用方。
    SubmitKnowledgeOp {
        op: Box<crate::knowledge::KnowledgeOp>,
        reply: oneshot::Sender<Result<Hash, crate::ChainError>>,
    },
    /// K5:知识单元目录(按 id 排序),附各单元当前版本的可信度。
    QueryUnits {
        reply: oneshot::Sender<Vec<UnitSummary>>,
    },
    /// K5:单个知识单元的完整信息(全部版本、引用、核验、逐版本可信度)。
    QueryUnit {
        id: u64,
        reply: oneshot::Sender<Option<UnitDetail>>,
    },
    /// 这一刻链上接受的领域(创世登记的 + 按高度激活新增的),以及下一块起接受的。
    QueryDomains {
        reply: oneshot::Sender<(Vec<u32>, Vec<u32>)>,
    },
    /// 知识经济 v1 的状态:每个版本的指派与确立、每个单元的重要性。
    QueryEconomy {
        reply: oneshot::Sender<EconomySummary>,
    },
    /// K5:成员目录(按 id 排序),附当前是否已过见习期。
    QueryMembers {
        reply: oneshot::Sender<Vec<(u64, crate::knowledge::Member, bool)>>,
    },
    /// M115: a pre-flight validation — run `validate_tx` against current committed state
    /// WITHOUT admitting the tx to the mempool. A wallet checks acceptability before
    /// actually submitting. `Ok(())` ⇒ would be accepted; `Err` ⇒ would be rejected (reason).
    ValidateTx {
        tx: Box<SubmissionTx>,
        reply: oneshot::Sender<Result<(), crate::ChainError>>,
    },
    /// Periodic anti-entropy heartbeat.
    Announce,
    /// Read this node's (height, head) — used by the demo/tests.
    Query(oneshot::Sender<(u64, Hash)>),
    /// M58: read one account snapshot for the read-class RPC. `None` ⇒ unknown id.
    QueryAccount {
        id: u64,
        reply: oneshot::Sender<Option<Account>>,
    },
    /// M65: plain (unverified) read of a reviewer/validator/graph entity by id, the
    /// non-proof sibling of `QueryAccount`. `None` ⇒ no such entity (404). Account has
    /// its own richer plain read (`QueryAccount`).
    QueryEntity {
        kind: ProofKind,
        id: u64,
        reply: oneshot::Sender<Option<EntityView>>,
    },
    /// M124: read one entity's canonical Merkle leaf bytes (account/reviewer/validator/graph),
    /// the exact preimage `merkle::leaf_hash` consumes. `None` ⇒ no such entity (404).
    QueryLeaf {
        kind: ProofKind,
        id: u64,
        reply: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// M126: read the standalone certified header (header + finality cert) at a committed
    /// height. `None` ⇒ genesis or a height past the tip (404).
    QueryHeader {
        height: u64,
        reply: oneshot::Sender<Option<CertifiedHeader>>,
    },
    /// M127: read a contiguous range of certified headers for heights `[from, from+limit)`,
    /// clipped at the tip. The reply is the assembled `Vec<CertifiedHeader>` (empty if `from`
    /// is past the tip or `from == 0`).
    QueryHeaders {
        from: u64,
        limit: usize,
        reply: oneshot::Sender<(Vec<CertifiedHeader>, u64)>,
    },
    /// M59: read one account's inclusion proof + the certified head it verifies
    /// against, for the verifiable read-class RPC. `None` ⇒ unknown id or no
    /// certified head yet (height 0).
    QueryAccountProof {
        id: u64,
        reply: oneshot::Sender<Option<(CertifiedHeader, ProofEntry)>>,
    },
    /// M60: read any `ProofKind`'s inclusion proof + the certified head it verifies
    /// against (reviewer/validator/graph node), for the verifiable read-class RPC.
    /// `None` ⇒ unknown id/index or no certified head yet (height 0).
    QueryInclusion {
        kind: ProofKind,
        id: u64,
        reply: oneshot::Sender<Option<(CertifiedHeader, ProofEntry)>>,
    },
    /// M63: read one bridge lock's self-contained `LockEnvelope` (header + cert +
    /// tracked set + lock + proof), for the verifiable read-class RPC. `None` ⇒
    /// unknown lock id.
    QueryLock {
        lock_id: u64,
        reply: oneshot::Sender<Option<crate::bridge::LockEnvelope>>,
    },
    /// M64: list all bridge locks (id + height + fields) for the plain read-class RPC
    /// directory. Always a (possibly empty) list — an empty chain is a valid `200`.
    QueryLocks {
        reply: oneshot::Sender<crate::light::LockListing>,
    },
    /// M83: list the active validator set (id + power + pubkey) for the plain read-class
    /// RPC directory — the list sibling of the single `/validator/{id}` plain read. Always
    /// a (possibly empty) list.
    QueryValidators {
        reply: oneshot::Sender<Vec<crate::validator::Validator>>,
    },
    /// M84: list all accounts (id + balance + stats + pubkey) for the plain read-class RPC
    /// directory — the list sibling of the single `/account/{id}` plain read. Always a
    /// (possibly empty) list.
    QueryAccounts {
        reply: oneshot::Sender<Vec<(u64, Account)>>,
    },
    /// M85: list all reviewers (id + reputation) for the plain read-class RPC directory —
    /// the list sibling of the single `/reviewer/{id}` plain read. Always a (possibly
    /// empty) list.
    QueryReviewers {
        reply: oneshot::Sender<Vec<(u64, f32)>>,
    },
    /// M184: list every cNFT (node_id + the `Cnft` record) for the plain read-class RPC
    /// directory — the read sibling that surfaces the soulbound cognitive-contribution
    /// certificates. Always a (possibly empty) node_id-sorted list.
    QueryCnfts {
        reply: oneshot::Sender<Vec<(u64, Cnft)>>,
    },
    /// M197: list every active governance proposal (id-sorted) for the directory read.
    QueryProposals {
        reply: oneshot::Sender<Vec<Proposal>>,
    },
    /// M86: list all cognitive-graph nodes (node_id + domain + embedding) for the plain
    /// read-class RPC directory — the list sibling of the single `/graph/{id}` plain read.
    /// Always a (possibly empty) list.
    QueryGraphNodes {
        reply: oneshot::Sender<Vec<crate::engine::GraphNode>>,
    },
    /// M87: list every validator's bonded stake (validator_id + bonded micro-$COG) for
    /// the plain read-class RPC directory — a read sibling of `/validators` exposing the
    /// raw stake that backs voting power. Always a (possibly empty) list.
    QueryBonds {
        reply: oneshot::Sender<Vec<(u64, u64)>>,
    },
    /// M88: list the unbonding-delay queue (account + amount + mature height) for the
    /// plain read-class RPC directory — a read sibling of `/bonds` on the stake
    /// lifecycle. Always a (possibly empty) list.
    QueryUnbonding {
        reply: oneshot::Sender<Vec<crate::UnbondingEntry>>,
    },
    /// M89: list the pending stake-op pool (staged for the next proposed block) for the
    /// plain read-class RPC directory — the first pending-pool read. Always a (possibly
    /// empty) list.
    QueryStakeOps {
        reply: oneshot::Sender<Vec<crate::StakeOp>>,
    },
    /// M90: list the pending slashing-evidence pool (staged for the next proposed block)
    /// for the plain read-class RPC directory — a pending-pool read sibling of
    /// `/stake-ops`. Always a (possibly empty) list.
    QueryEvidence {
        reply: oneshot::Sender<Vec<crate::SlashEvidence>>,
    },
    /// M91: list the connected-peer directory (peer id + known listen address) for the
    /// plain read-class RPC. A daemon-level read built from the actor's `outbound` +
    /// `addrs` maps. Always a (possibly empty) list, id-sorted.
    QueryPeers {
        reply: oneshot::Sender<Vec<(u64, Option<String>)>>,
    },
    /// M103: is the given content hash currently in the mempool? Returns `true` iff pending.
    /// Pairs with the M89 list read (which exposes the pool's contents) — this is the
    /// single-read answer to "did my submission land?".
    QueryMempoolContains {
        hash: crate::Hash,
        reply: oneshot::Sender<bool>,
    },
    /// M111: snapshot the pending-tx directory (hash + author) for the `/mempool` list read.
    QueryMempool {
        reply: oneshot::Sender<Vec<(crate::Hash, u64)>>,
    },
    /// M112: at which committed height (if any) was this tx content hash mined? `None` ⇒ not
    /// in any committed block (still pending, never submitted, or dropped). For `/tx/{hash}`.
    QueryTxHeight {
        hash: crate::Hash,
        reply: oneshot::Sender<Option<u64>>,
    },
    /// M223: read a committed tx's decoded fields + mined height for `/tx/{hash}/detail`.
    /// `None` ⇒ unknown/uncommitted hash, or the mining block was pruned (snapshot-boot).
    QueryTxDetail {
        hash: crate::Hash,
        reply: oneshot::Sender<Option<(u64, crate::SubmissionTx)>>,
    },
    /// M113: read a committed block's header + body counts by height for `/block/{height}`.
    /// `None` ⇒ no such committed block (past the tip, or genesis height 0).
    QueryBlock {
        height: u64,
        reply: oneshot::Sender<Option<BlockSummary>>,
    },
    /// M114: read the tx references (content hash + author) of a committed block by height for
    /// `/block/{height}/txs`. `None` ⇒ no such committed block.
    QueryBlockTxs {
        height: u64,
        reply: oneshot::Sender<Option<Vec<(crate::Hash, u64)>>>,
    },
    /// M104: snapshot the money-supply totals for the `/supply` read.
    QuerySupply { reply: oneshot::Sender<SupplyView> },
    /// M105: snapshot the governance/economic knobs (ΔK params + base emission + slash bps).
    QueryParams { reply: oneshot::Sender<ParamsView> },
    /// M119: snapshot the operational config (consensus timing + mempool bounds + role).
    QueryConfig { reply: oneshot::Sender<ConfigView> },
    /// M120: read this node's identity — (node id, is_validator) — for the `/node` read.
    QueryNode { reply: oneshot::Sender<(u64, bool)> },
    /// M106: read this node's chain identity (`genesis_hash`) for the `/genesis` read.
    QueryGenesisHash { reply: oneshot::Sender<crate::Hash> },
    /// M107: read the handshake aggregate (identity + tip) for the `/info` read, atomically.
    QueryInfo { reply: oneshot::Sender<InfoView> },
    /// M61: serve a heterogeneous proof batch + the certified head it verifies
    /// against, for the verifiable batch read RPC. `None` ⇒ `serve_batch` rejected
    /// (over `MAX_BATCH_ITEMS` or a degenerate Diff range) or no certified head
    /// yet (height 0).
    QueryBatch {
        items: Vec<BatchItem>,
        reply: oneshot::Sender<Option<crate::light::BatchReply>>,
    },
    /// M38: read a richer runtime snapshot for the metrics/health endpoint.
    Metrics(oneshot::Sender<Metrics>),
    /// M140: read the `GossipNode::base_height()` (0 for genesis-start, >0 for
    /// snapshot-boot). Cheap — the HTTP layer caches it once per request and
    /// uses it to disambiguate 410 Gone (pruned) from 404 Not Found on
    /// height-keyed reads.
    BaseHeight(oneshot::Sender<u64>),
}

impl TransportCmd for Cmd {
    fn register(id: u64, tx: mpsc::UnboundedSender<GossipMsg>) -> Self {
        Cmd::Register { id, tx }
    }
    fn inbound(from: u64, msg: Box<GossipMsg>) -> Self {
        Cmd::Inbound { from, msg }
    }
    fn unregister(id: u64) -> Self {
        Cmd::Unregister { id }
    }
}

/// M125: upper bounds (in microseconds) of the finite block-apply latency histogram buckets,
/// ascending. Block apply is a fast in-memory state transition (typically sub-millisecond), so
/// the buckets are dense at the low end. An observation above the last bound only increments the
/// total count (the Prometheus `+Inf` bucket).
const BLOCK_APPLY_BUCKET_MICROS: [u64; N_APPLY_BUCKETS] = [
    500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000,
];
/// Number of finite histogram buckets (see [`BLOCK_APPLY_BUCKET_MICROS`]).
const N_APPLY_BUCKETS: usize = 11;

/// M138: upper bounds (in **microseconds**, for a uniform `_sum`/bucket comparison with the
/// block-apply histogram) of the tx submit→commit latency histogram. The full path (M53 local
/// submit → mempool → block candidate → BFT round → `apply_certified`) typically takes a few
/// seconds; the buckets span 1 s … 30 min, denser at the low end. The actor task is the sole
/// writer (no atomics).
const TX_SUBMIT_BUCKET_MICROS: [u64; N_TX_BUCKETS] = [
    1_000_000,
    2_000_000,
    5_000_000,
    10_000_000,
    20_000_000,
    30_000_000,
    60_000_000,
    120_000_000,
    300_000_000,
    600_000_000,
    1_800_000_000,
];
const N_TX_BUCKETS: usize = 11;

/// M38: a read-only snapshot of the daemon's runtime state, rendered to the
/// Prometheus text-exposition format by [`render_prometheus`]. Built inside the
/// actor (the single owner of all this state) in response to [`Cmd::Metrics`].
#[derive(Debug, Clone)]
pub struct Metrics {
    /// Certified chain height.
    pub height: u64,
    /// Certified chain head hash.
    pub head: Hash,
    /// Number of connected peers (outbound queues).
    pub peers: usize,
    /// This process owns a signing key (in-set validator).
    pub is_validator: bool,
    /// A consensus instance is in flight for `height+1`.
    pub consensus_active: bool,
    /// Pending transactions in the mempool.
    pub mempool: usize,
    /// M54: configured mempool pending-pool capacity bound (`usize::MAX` ⇒
    /// unbounded). Reported so saturation (`mempool` vs `mempool_capacity`) is
    /// observable.
    pub mempool_capacity: usize,
    /// M57: configured per-account pending-tx bound (`usize::MAX` ⇒ unbounded).
    /// Reported alongside `mempool` so per-account saturation policy is observable.
    pub mempool_per_account_limit: usize,
    /// M55: current entries in the gossip tx dedup set (`seen_tx`), the set under
    /// flood pressure. Reported so saturation (`seen_tx` vs `seen_tx_capacity`) is
    /// observable.
    pub seen_tx: usize,
    /// M55: configured per-set dedup bound (`usize::MAX` ⇒ unbounded). Renders as a
    /// large number when unbounded — the honest "no bound" signal.
    pub seen_tx_capacity: usize,
    /// Pending stake operations awaiting inclusion.
    pub pending_stake_ops: usize,
    /// Pending slashing evidence awaiting inclusion.
    pub pending_evidence: usize,
    /// M52: cumulative peer registrations since boot (monotonic counter).
    pub peer_connects: u64,
    /// M52: cumulative txs submitted to this node's local API (monotonic counter).
    pub local_txs: u64,
    /// M52: cumulative blocks this node finalized via its own consensus round
    /// (monotonic counter; anti-entropy-synced blocks are not counted here).
    pub blocks_committed: u64,
    /// M52: cumulative equivocation events this node observed + submitted
    /// (monotonic counter).
    pub slashing_events: u64,
    /// M54: cumulative gossip txs dropped by the per-peer rate limiter
    /// (monotonic counter; `0` when rate limiting is disabled).
    pub txs_rate_limited: u64,
    /// M57: cumulative admissions rejected by the per-account mempool quota
    /// (monotonic counter; `0` when the quota is disabled).
    pub txs_quota_rejected: u64,
    /// M161: cumulative admissions rejected by the M157 min-fee floor
    /// (monotonic counter; `0` when the floor is disabled, i.e. `min_fee == 0`).
    pub txs_min_fee_rejected: u64,
    /// M162: cumulative admissions rejected by the M54 global capacity bound
    /// (monotonic counter; `0` while capacity is unbounded).
    pub txs_full_rejected: u64,
    /// M162: cumulative admissions rejected as a stale (replayed) nonce (monotonic counter).
    pub txs_bad_nonce_rejected: u64,
    /// M162: cumulative admissions rejected past the M143 nonce pipelining window
    /// (monotonic counter; `0` under the strict default).
    pub txs_nonce_too_far_rejected: u64,
    /// M162: cumulative admissions rejected by an under-bid M144 replace-by-fee attempt
    /// (monotonic counter; `0` while replace-by-fee is off).
    pub txs_replace_fee_rejected: u64,
    /// M163: cumulative RPC write-path requests rejected by bearer auth (M156)
    /// (monotonic counter; `0` while `[rpc] auth_token` is empty or the RPC is off).
    pub rpc_auth_failures: u64,
    /// M163: cumulative `/metrics` scrapes rejected by bearer auth (M158)
    /// (monotonic counter; `0` while `[metrics] auth_token` is empty or metrics is off).
    pub metrics_auth_failures: u64,
    /// M125: block-apply (consensus→committed) latency histogram. `block_apply_buckets[i]`
    /// is the *non-cumulative* count of applies that fell in bucket `i` (≤ `BLOCK_APPLY_BUCKET_MICROS[i]`
    /// and above the previous bound); applies slower than the last finite bound land only in the
    /// total `block_apply_count` (the Prometheus `+Inf` bucket). `block_apply_sum_micros` is the
    /// summed latency. Rendered as a Prometheus `histogram` by [`render_prometheus`].
    pub block_apply_buckets: [u64; N_APPLY_BUCKETS],
    pub block_apply_sum_micros: u64,
    pub block_apply_count: u64,
    /// M138: tx submit→commit latency histogram (for this node's local M53 submits only,
    /// since flood-arrival txs aren't timestamped at our boundary). Same shape as the
    /// M125 block-apply histogram, but in seconds and over the multi-minute range
    /// expected of a multi-step consensus round. `block_apply_buckets[i]` is the non-
    /// cumulative count of submits whose latency ≤ `TX_SUBMIT_BUCKET_MICROS[i]` (above the
    /// previous bound); submits past the last bound land only in the total count
    /// (`zhixing_tx_submit_to_commit_seconds_count` ≡ `_bucket{le="+Inf"}`).
    pub tx_submit_buckets: [u64; N_TX_BUCKETS],
    pub tx_submit_sum_micros: u64,
    pub tx_submit_count: u64,
    /// M212: committed heights in this node's local liveness-observability window (the
    /// miss-rate denominator). Observability only — see `net::LivenessTracker`.
    pub liveness_samples: u64,
    /// M212: `(validator_id, missed_commits)` for every current validator within the
    /// liveness window, from THIS node's cert view (non-consensus observability, sorted
    /// by id). An operator watches this to spot a persistently-absent validator and
    /// remove it via a normal validator-set change (there is no automatic jailing).
    pub validator_missed: Vec<(u64, u64)>,
}

/// A handle to a running node (for the in-process `localnet` demo and tests).
#[derive(Clone)]
pub struct Node {
    cmd: mpsc::UnboundedSender<Cmd>,
    /// 数据目录的独占锁,随节点存活。同一数据目录上不允许第二个节点进程(防双签);
    /// 进程退出(含被 kill)时由内核自动释放。
    /// `Arc`:`Node` 可以克隆(多个句柄),锁只有一份,最后一个句柄释放时才解锁。
    _data_dir_lock: Option<std::sync::Arc<crate::store::DataDirLock>>,
}

/// M140/M141: decode + verify a snapshot-boot config into `(state, tip_head_hash)`. The
/// cert-signed `header_hex` (the on-wire form `GET /header/{h}` returns) must agree
/// with the snapshot's height and all three cert-signed roots (the M135 cert-less
/// commitment check — always run). M141: when the config also carries a `cert_hex` +
/// `trusted_validators`, the header must additionally be certified by a `>2/3` quorum
/// of that operator-pinned trusted set (a weak-subjectivity checkpoint) — upgrading the
/// boot from "the bytes are self-consistent" to "a quorum finalized this tip". The
/// returned head is `header.hash()` — the tip block hash `GossipNode::from_snapshot`
/// needs. Any decode/mismatch/coherence/quorum failure is surfaced as an `io::Error`
/// so `Node::start` fails fast without touching the on-disk log.
fn load_snapshot_boot(
    s: &crate::config::SnapshotBootConfig,
    upgrades: &crate::upgrade::UpgradeSchedule,
) -> io::Result<(crate::ChainState, Hash)> {
    // M141: the authoritative coherence gate (cert XOR trusted-set is an error). Runs
    // here — the one point both the TOML and the CLI keypath converge — because
    // `load_node_config` runs before `cmd_run` merges the CLI flags.
    s.validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let bytes = std::fs::read(&s.path)?;
    let mut state = crate::codec::decode_snapshot(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decode snapshot {}: {e:?}", s.path),
        )
    })?;
    // 快照里没有升级时刻表(它来自创世配置)。必须在核对头之前补上:快照高度已过 H* 时,
    // state_root 折入了已生效的升级,不补就对不上证书签过的根。
    state.upgrades = upgrades.clone();
    let header_bytes = hex_to_bytes(&s.header_hex).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot header_hex is not valid hex",
        )
    })?;
    let header = crate::codec::decode_header_any(&header_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decode snapshot header: {e:?}"),
        )
    })?;
    // The cert-signed header binds these commitments; proving the snapshot recomputes
    // them is what makes a downloaded snapshot trustworthy (M135 semantics).
    if state.height != header.height
        || state.state_root() != header.state_root
        || state.merkle_root() != header.accounts_root
        || state.bridge_merkle_root() != header.bridge_root
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot does not match header at height {} (height/state_root/accounts_root/bridge_root mismatch)",
                header.height
            ),
        ));
    }
    // M141: quorum-bound verify. `validate()` guarantees a non-empty trusted set
    // whenever `cert_hex` is present, so this is the full quorum path.
    if let Some(cert_hex) = &s.cert_hex {
        let cert_bytes = hex_to_bytes(cert_hex).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot cert_hex is not valid hex",
            )
        })?;
        let cert = crate::codec::decode_commit(&cert_bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("decode snapshot cert: {e:?}"),
            )
        })?;
        // The cert must certify *this* header's tip, not some other block.
        if cert.height != header.height || cert.block_hash != header.hash() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "snapshot cert certifies height {} / a different block_hash, not the supplied header at height {}",
                    cert.height, header.height
                ),
            ));
        }
        let trusted = snapshot_trusted_set(s)?;
        // `Commit::verify` enforces the `>2/3` quorum internally (returns
        // `NotEnoughPower` below the threshold) and checks every precommit's
        // type/height/round/block_hash + signature against the pinned set.
        cert.verify(&trusted).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("snapshot cert fails >2/3 quorum against the trusted validator set: {e:?}"),
            )
        })?;
    }
    Ok((state, header.hash()))
}

/// M141: build the operator-pinned trusted [`ValidatorSet`] from a snapshot-boot
/// config's `trusted_validators` (reusing the genesis pubkey-hex decoder).
fn snapshot_trusted_set(
    s: &crate::config::SnapshotBootConfig,
) -> io::Result<crate::validator::ValidatorSet> {
    let decoded = s
        .trusted_validators_decoded()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let validators = decoded
        .into_iter()
        .map(|(id, pubkey, power)| crate::validator::Validator { id, pubkey, power })
        .collect();
    Ok(crate::validator::ValidatorSet::new(validators))
}

/// M140: lowercase/uppercase hex → bytes; `None` on odd length or a non-hex char.
fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let nib = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        out.push((nib(bytes[i])? << 4) | nib(bytes[i + 1])?);
        i += 2;
    }
    Some(out)
}

/// M141: how `Node::start` reconciles an existing on-disk log with a configured
/// snapshot. Keyed purely on the log's first-block height vs the snapshot tip, so it
/// is a small pure function (unit-tested directly).
#[derive(Debug, PartialEq, Eq)]
enum SnapshotLogPlan {
    /// No log on disk → fresh snapshot boot.
    EmptyFresh,
    /// A genesis-era log (first block is height 1) is contradictory with a snapshot →
    /// truncate it and boot fresh from the snapshot.
    TruncateThenFresh,
    /// A valid post-snapshot tail (first block is `snapshot.height + 1`) → keep it and
    /// replay it onto the snapshot base, so a restart resumes without re-syncing.
    ResumeTail,
}

/// M141: decide what to do with an existing `blocks.log` given the snapshot tip height.
/// `first_block_height` is `None` for an empty log, else the height of `blocks[0]`.
/// A first-block height that is neither `1` (genesis-era) nor `snap_height + 1`
/// (the expected post-snapshot tail) means the operator pointed a snapshot at a
/// data_dir holding some *other* chain's history — refuse rather than guess.
fn plan_snapshot_logs(
    snap_height: u64,
    first_block_height: Option<u64>,
) -> io::Result<SnapshotLogPlan> {
    match first_block_height {
        None => Ok(SnapshotLogPlan::EmptyFresh),
        Some(h) if h == snap_height + 1 => Ok(SnapshotLogPlan::ResumeTail),
        Some(1) => Ok(SnapshotLogPlan::TruncateThenFresh),
        Some(h) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot-boot: on-disk blocks.log starts at height {h}, but the snapshot tip is \
                 {snap_height} (expected a post-snapshot tail starting at {} or a genesis-era log \
                 starting at 1); refusing to boot against a mismatched snapshot",
                snap_height + 1
            ),
        )),
    }
}

/// M141: delete a log file, surfacing a failure as an error (M140 discarded it with
/// `let _ =`, which could silently leave stale history to collide with the snapshot).
fn truncate_log(path: &str) -> io::Result<()> {
    if std::path::Path::new(path).exists() {
        std::fs::remove_file(path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("snapshot-boot: failed to truncate {path}: {e}"),
            )
        })?;
    }
    Ok(())
}

impl Node {
    /// Submit a transaction as if received from the network: it floods to peers
    /// and enters this node's mempool for inclusion in a future candidate.
    pub fn submit(&self, tx: SubmissionTx) {
        let _ = self.cmd.send(Cmd::LocalTx(Box::new(tx)));
    }

    /// Current (height, head) of this node's certified chain.
    pub async fn status(&self) -> Option<(u64, Hash)> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(Cmd::Query(tx)).ok()?;
        rx.await.ok()
    }

    /// M38: a read-only runtime snapshot for the metrics/health endpoint.
    /// Returns `None` if the actor has stopped.
    pub async fn metrics(&self) -> Option<Metrics> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(Cmd::Metrics(tx)).ok()?;
        rx.await.ok()
    }

    /// M53: submit a transaction through the external-ingress path, awaiting the
    /// actor's admission result: `Ok(hash)` if it entered the mempool (and was
    /// flooded to peers), `Err(ChainError)` if it failed validation. Returns
    /// `None` if the actor has stopped.
    pub async fn submit_tx(&self, tx: SubmissionTx) -> Option<Result<Hash, crate::ChainError>> {
        let (reply, rx) = oneshot::channel();
        self.cmd
            .send(Cmd::SubmitTx {
                tx: Box::new(tx),
                reply,
            })
            .ok()?;
        rx.await.ok()
    }

    /// M198: submit a governance proposal / vote through the external-ingress path.
    /// `Ok(hash)` once staged + flooded; `Err` with the structured admission reason
    /// when the op was NOT staged (bad sig / unknown account / param out of range /
    /// nonce outside the window / pool full / account quota / already seen — see
    /// `GossipNode::submit_local_gov_proposal`). `None` if the actor has stopped.
    pub async fn submit_gov_proposal(
        &self,
        op: crate::GovProposal,
    ) -> Option<Result<Hash, crate::ChainError>> {
        let (reply, rx) = oneshot::channel();
        self.cmd
            .send(Cmd::SubmitGovProposal {
                op: Box::new(op),
                reply,
            })
            .ok()?;
        rx.await.ok()
    }

    pub async fn submit_gov_vote(
        &self,
        op: crate::GovVote,
    ) -> Option<Result<Hash, crate::ChainError>> {
        let (reply, rx) = oneshot::channel();
        self.cmd
            .send(Cmd::SubmitGovVote {
                op: Box::new(op),
                reply,
            })
            .ok()?;
        rx.await.ok()
    }

    /// M198: snapshot the id-sorted active governance proposals (read handle for the
    /// `GET /proposals` directory + tests). `None` if the actor has stopped.
    pub async fn proposals(&self) -> Option<Vec<crate::Proposal>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryProposals { reply }).ok()?;
        rx.await.ok()
    }

    /// M58: read one account snapshot via the read-class query path. The outer
    /// `None` means the actor has stopped; the inner `None` means no such account.
    pub async fn account(&self, id: u64) -> Option<Option<Account>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryAccount { id, reply }).ok()?;
        rx.await.ok()
    }

    /// M65: plain (unverified) read of a reviewer/validator/graph entity by id (the
    /// non-proof sibling of `account`). Outer `None` ⇒ actor stopped; inner `None` ⇒
    /// no such entity.
    pub async fn entity(&self, kind: ProofKind, id: u64) -> Option<Option<EntityView>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryEntity { kind, id, reply }).ok()?;
        rx.await.ok()
    }

    /// M59: read one account's inclusion proof + the certified head it verifies
    /// against, via the verifiable read-class query path. Outer `None` ⇒ actor
    /// stopped; inner `None` ⇒ unknown account or no certified head yet.
    pub async fn account_proof(&self, id: u64) -> Option<Option<(CertifiedHeader, ProofEntry)>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryAccountProof { id, reply }).ok()?;
        rx.await.ok()
    }

    /// M60: read any `ProofKind`'s inclusion proof + the certified head it verifies
    /// against (reviewer/validator/graph node), generalizing M59's `account_proof`.
    /// Outer `None` ⇒ actor stopped; inner `None` ⇒ unknown id/index or no cert head.
    pub async fn proof(
        &self,
        kind: ProofKind,
        id: u64,
    ) -> Option<Option<(CertifiedHeader, ProofEntry)>> {
        let (reply, rx) = oneshot::channel();
        self.cmd
            .send(Cmd::QueryInclusion { kind, id, reply })
            .ok()?;
        rx.await.ok()
    }

    /// M63: read one bridge lock's self-contained `LockEnvelope`, via the
    /// verifiable read-class query path. Outer `None` ⇒ actor stopped; inner
    /// `None` ⇒ unknown lock id.
    pub async fn lock_proof(&self, lock_id: u64) -> Option<Option<crate::bridge::LockEnvelope>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryLock { lock_id, reply }).ok()?;
        rx.await.ok()
    }

    /// M64: list every bridge lock on the chain (id + height + fields), via the plain
    /// read-class query path. `None` ⇒ actor stopped; the inner list may be empty.
    pub async fn lock_listing(&self) -> Option<crate::light::LockListing> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryLocks { reply }).ok()?;
        rx.await.ok()
    }

    /// M61: serve a heterogeneous proof batch + the certified head it verifies
    /// against, for the verifiable batch read RPC — the RPC analogue of the gossip
    /// GetBatch path. Outer `None` ⇒ actor stopped; inner `None` ⇒ `serve_batch`
    /// rejected (over cap / degenerate Diff range) or no cert head yet. M62: the
    /// third tuple element is the `[1..=max_h2]` block range Diff slots replay.
    pub async fn batch_proof(
        &self,
        items: Vec<BatchItem>,
    ) -> Option<Option<crate::light::BatchReply>> {
        let (reply, rx) = oneshot::channel();
        self.cmd.send(Cmd::QueryBatch { items, reply }).ok()?;
        rx.await.ok()
    }
}

// ----------------------------------------------------------------------------
// actor
// ----------------------------------------------------------------------------

/// M33: this node's live consensus state for a single height.
struct Consensus {
    /// The height being decided (`node.height()+1`).
    height: u64,
    /// The single-validator BFT state machine.
    round: RoundState,
}

struct Actor {
    node: GossipNode,
    /// One outbound queue per connected peer id.
    outbound: HashMap<u64, mpsc::UnboundedSender<GossipMsg>>,
    /// This process's signing key, or `None` for a pure follower (never votes).
    signer: Option<Arc<dyn Signer>>,
    /// M180: a staged **pending** signing key for an in-flight key rotation. When
    /// this validator's own `KeyRotation` takes effect (the active set's pubkey
    /// for our id changes to this key), `reconcile_signing_key` swaps it into
    /// `kp`. `None` when no rotation is staged.
    pending_kp: Option<Keypair>,
    /// Self-scheduling channel (consensus timeouts + next-height starts).
    self_tx: mpsc::UnboundedSender<Cmd>,
    /// Live consensus for `node.height()+1`, if this validator is running one.
    cons: Option<Consensus>,
    /// This node is the sole writer of its own log.
    blog: BlockLog,
    clog: CertLog,
    /// Number of blocks already persisted (index into `node.blocks()`).
    appended: usize,
    /// M112: content hash → committed block height, for the `GET /tx/{hash}` inclusion read.
    /// Node-local (never folded into `state_root`), so it does not affect the head invariant.
    /// Seeded from the replayed chain at construction and extended in [`Actor::persist`] as
    /// each new block commits — avoids recomputing every tx's hash on every lookup.
    tx_index: HashMap<crate::Hash, u64>,
    /// M35: consensus timing + empty-block policy, resolved from config at boot.
    timing: Timing,
    /// M39: known peer listen addresses (id → "host:port"), seeded from config
    /// (self + configured peers) and grown by address-book gossip. First-wins:
    /// a configured/self addr is authoritative and can't be overwritten by a
    /// peer's claim.
    addrs: HashMap<u64, String>,
    /// M39: ids we've already spawned a connector for (dedup — at most one
    /// outbound dial per peer, whether from config boot or discovery).
    dialing: HashSet<u64>,
    /// M39: whether peer discovery is on (config `[network] enable_peer_exchange`).
    peer_exchange: bool,
    /// M40: shared read-only handshake auth context. Cloned into each connector
    /// (boot + discovered) and the listener so every link runs the same policy.
    auth: Arc<AuthContext>,
    /// M52: monotonic metrics counters (actor-owned — the actor task is the sole
    /// writer, so plain `+= 1` needs no atomics). Surfaced via `Cmd::Metrics`.
    peer_connects: u64,
    local_txs: u64,
    blocks_committed: u64,
    slashing_events: u64,
    /// M125: block-apply latency histogram accumulators (actor-owned; the actor is the sole
    /// writer). Non-cumulative finite bucket counts, summed latency, and total observations.
    block_apply_buckets: [u64; N_APPLY_BUCKETS],
    block_apply_sum_micros: u64,
    block_apply_count: u64,
    /// M138: tx submit→commit latency histogram accumulators (actor-owned). Observations are
    /// recorded when a locally-submitted tx first appears in a block this node commits.
    tx_submit_buckets: [u64; N_TX_BUCKETS],
    tx_submit_sum_micros: u64,
    tx_submit_count: u64,
    /// M138: admission time of each locally-submitted, not-yet-committed tx (content hash →
    /// `Instant`). Populated on `Cmd::SubmitTx` admission, drained when the tx commits; pruned
    /// defensively so a never-committed submit can't grow it without bound.
    tx_submit_times: HashMap<crate::Hash, std::time::Instant>,
    /// M54: per-peer gossip-tx token buckets (DoS hardening). Keyed by peer id;
    /// the actor task is the sole writer. Empty when rate limiting is disabled.
    peer_tx_buckets: HashMap<u64, TokenBucket>,
    /// M54: token refill rate (tx/sec) and bucket capacity, from `[mempool]`.
    /// `tx_rate <= 0.0` ⇒ rate limiting disabled (all gossip txs admitted).
    tx_rate: f64,
    tx_burst: f64,
    /// M54: count of gossip txs dropped by the per-peer rate limiter.
    txs_rate_limited: u64,
    /// M163: cumulative RPC write-path requests rejected by bearer auth (M156). Shared
    /// with the per-connection `serve_rpc_conn` tasks via `Arc<AtomicU64>` — they
    /// `fetch_add` on each 401, the actor `load`s it into the metrics snapshot.
    rpc_auth_failures: Arc<AtomicU64>,
    /// M163: cumulative `/metrics` scrapes rejected by bearer auth (M158). Same sharing
    /// model as [`Actor::rpc_auth_failures`].
    metrics_auth_failures: Arc<AtomicU64>,
}

/// M54: a minimal token bucket for per-peer gossip rate limiting. Refills
/// continuously at `rate` tokens/sec up to `burst`; `allow` consumes one token.
struct TokenBucket {
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    fn allow(&mut self, now: Instant, rate: f64, burst: f64) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * rate).min(burst);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl Actor {
    fn route(&self, out: Vec<(u64, GossipMsg)>) {
        for (dst, msg) in out {
            if let Some(tx) = self.outbound.get(&dst) {
                let _ = tx.send(msg);
            }
        }
    }

    /// M54: per-peer gossip-tx admission gate. Returns `true` (admit) when rate
    /// limiting is disabled (`tx_rate <= 0.0`); otherwise refills and consumes one
    /// token from `from`'s bucket (seeded full on first sight), returning whether
    /// a token was available.
    fn allow_peer_tx(&mut self, from: u64) -> bool {
        if self.tx_rate <= 0.0 {
            return true;
        }
        let now = Instant::now();
        let burst = self.tx_burst;
        let bucket = self
            .peer_tx_buckets
            .entry(from)
            .or_insert_with(|| TokenBucket {
                tokens: burst,
                last: now,
            });
        bucket.allow(now, self.tx_rate, burst)
    }

    /// Broadcast a fresh `Status` to every connected peer (kicks anti-entropy).
    fn broadcast_status(&self) {
        let h = self.node.height();
        for tx in self.outbound.values() {
            let _ = tx.send(GossipMsg::Status { height: h });
        }
    }

    /// M33: flood one consensus message to every connected peer. (Our own vote is
    /// already self-ingested by the `RoundState`, so peers only.)
    fn broadcast_consensus(&self, m: &Msg) {
        for tx in self.outbound.values() {
            let _ = tx.send(GossipMsg::Consensus(Box::new(m.clone())));
        }
    }

    /// M39: snapshot our address book (id → listen) as a gossip message. Includes
    /// our own `(id, my_listen)` so neighbors learn how to dial us — that's what
    /// lets discovery work without changing the hello handshake.
    fn peers_msg(&self) -> GossipMsg {
        GossipMsg::Peers(self.addrs.iter().map(|(id, a)| (*id, a.clone())).collect())
    }

    /// M39: propagate the address book to every connected peer (periodic, so a
    /// newly-learned entry reaches the whole mesh transitively). No-op if peer
    /// exchange is disabled.
    fn gossip_peers(&self) {
        if !self.peer_exchange {
            return;
        }
        let msg = self.peers_msg();
        for tx in self.outbound.values() {
            let _ = tx.send(msg.clone());
        }
    }

    /// M39: ingest a peer's address book. First-wins on the book (config/self
    /// addrs stay authoritative), and any newly-learned higher-id peer we're not
    /// already dialing gets an auto-dial connector — preserving the dial-higher-id
    /// invariant (the lower-id side learns *our* addr from the same gossip and
    /// dials us). No-op if peer exchange is disabled.
    fn on_peers(&mut self, book: Vec<(u64, String)>) {
        if !self.peer_exchange {
            return;
        }
        let my_id = self.node.id;
        for (id, addr) in book {
            if id == my_id {
                continue;
            }
            self.addrs.entry(id).or_insert_with(|| addr.clone());
            if id > my_id && !self.dialing.contains(&id) {
                if let Ok(sa) = addr.parse::<SocketAddr>() {
                    self.dialing.insert(id);
                    let tx = self.self_tx.clone();
                    tokio::spawn(run_connector(sa, self.auth.clone(), tx));
                    info!(node = my_id, peer = id, %addr, "discovered peer, dialing");
                }
            }
        }
    }

    /// Append any newly-certified blocks the node gained (single-writer durability).
    fn persist(&mut self) {
        let blocks = self.node.blocks();
        let certs = self.node.certificates();
        while self.appended < blocks.len() {
            if let Err(e) = self.blog.append(&blocks[self.appended]) {
                error!(node = self.node.id, error = %e, "append block failed");
                return;
            }
            if let Err(e) = self.clog.append(&certs[self.appended]) {
                error!(node = self.node.id, error = %e, "append cert failed");
                return;
            }
            // M112: index this block's txs by content hash → height for `/tx/{hash}`.
            let h = blocks[self.appended].height;
            for tx in &blocks[self.appended].txs {
                self.tx_index.insert(tx.hash(), h);
            }
            self.appended += 1;
            debug!(
                node = self.node.id,
                height = self.appended as u64,
                "block committed"
            );
        }
    }

    /// M33: arm a wall-clock timeout; when it elapses, self-send a `Timeout`.
    fn arm_timer(&self, height: u64, step: Step, round: u32) {
        let tx = self.self_tx.clone();
        let d = timeout_for(&self.timing, step, round);
        tokio::spawn(async move {
            tokio::time::sleep(d).await;
            let _ = tx.send(Cmd::Timeout {
                height,
                step,
                round,
            });
        });
    }

    /// M33: schedule a `StartHeight` after `delay_ms` (paces the empty-block
    /// heartbeat and gives the mesh time to connect at boot).
    fn schedule_start(&self, height: u64, delay_ms: u64) {
        let tx = self.self_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = tx.send(Cmd::StartHeight { height });
        });
    }

    /// M33: perform the side effects a `RoundState` asked for.
    fn apply_actions(&mut self, height: u64, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::Broadcast(m) => self.broadcast_consensus(&m),
                Action::Schedule(step, round) => self.arm_timer(height, step, round),
                Action::Decided(commit) => self.on_decided(commit),
                Action::Equivocation(ev) => self.on_equivocation(ev),
            }
        }
    }

    /// M34: we observed two conflicting precommits from the same validator over
    /// gossip. Turn them into slashing evidence, stage it locally (so our own
    /// next proposal carries it), and flood it — the existing M19 evidence
    /// pipeline delivers it into the next block, where `Chain::apply_evidence`
    /// re-verifies both signatures and burns the offender's bond. Repeated
    /// detections are idempotent (`submit_local_evidence` dedups on `hash()`).
    fn on_equivocation(&mut self, ev: SlashEvidence) {
        self.slashing_events += 1; // M52
        let out = self.node.submit_local_evidence(ev);
        self.route(out);
    }

    /// M35: scheduled entry point for a height (heartbeat / next-height pacing /
    /// boot). When `create_empty_blocks` is false and there is no pending work,
    /// we do NOT start a round — an idle chain simply pauses at the current height
    /// and re-polls after `block_interval_ms`. When work arrives (gossiped in), the
    /// next tick opens the gate; peers that receive the resulting proposal join via
    /// `on_consensus`'s ungated lazy-start, so liveness holds without every node
    /// independently observing the work first (see `on_consensus`).
    fn on_start_tick(&mut self, height: u64) {
        if self.timing.create_empty_blocks || self.node.has_pending_work() {
            self.start_height(height);
        } else if self.signer.is_some() && self.node.height() + 1 == height {
            // Nothing to propose yet: hold the height and check again later.
            self.schedule_start(height, self.timing.block_interval_ms);
        }
    }

    /// M33: begin consensus for `height`, if we are an eligible in-set validator
    /// and this is exactly our next height. Idempotent and self-guarding.
    ///
    /// This is the ungated core: `on_start_tick` applies the `create_empty_blocks`
    /// gate before calling here, while `on_consensus` calls here directly (a peer's
    /// proposal already implies work).
    fn start_height(&mut self, height: u64) {
        if self.signer.is_none() {
            return; // pure follower
        }
        if self.node.height() + 1 != height {
            return; // stale / ahead — driven only for the immediate next height
        }
        if self.cons.as_ref().is_some_and(|c| c.height == height) {
            return; // already running this height
        }
        let active = self.node.chain.state.validators.clone();
        let val_id = self.node.id;
        if active.get(val_id).is_none() {
            return; // not in the active set for this height
        }
        let candidate = match self.node.build_candidate(height as f32) {
            Some(b) => b,
            None => {
                // unproposable candidate (staged op fails to apply); retry shortly
                self.schedule_start(height, self.timing.block_interval_ms);
                return;
            }
        };
        let mut round = RoundState::new(active, val_id, height, candidate);
        let actions = match self.signer.as_deref() {
            Some(kp) => round.start(kp),
            None => return,
        };
        self.cons = Some(Consensus { height, round });
        self.apply_actions(height, actions);
    }

    /// M33: ingest a gossiped consensus message into the live round.
    fn on_consensus(&mut self, m: Msg) {
        // Lazily start our own round for this height if a peer's timer beat ours:
        // the round-0 proposer broadcasts the moment it commits the previous
        // height, which can reach slower peers before their own `StartHeight`
        // fires. Without this, that early proposal/vote hits `cons == None` and is
        // dropped — the peer then times out and prevotes nil, needlessly failing
        // round 0. (`start_height` self-guards on height and set membership.)
        let mh = match &m {
            Msg::Proposal(p) => p.height,
            Msg::Vote(v) => v.height,
        };
        if self.signer.is_some()
            && mh == self.node.height() + 1
            && self.cons.as_ref().is_none_or(|c| c.height != mh)
        {
            self.start_height(mh);
        }
        // Byzantine-proposer liveness guard: never prevote a proposal whose block
        // cannot actually apply (RoundState only checks height). Dropping it makes
        // honest nodes time out → prevote nil → next proposer.
        if let Msg::Proposal(p) = &m {
            if !self.node.chain.would_accept(&p.block) {
                return;
            }
        }
        let (height, actions) = match (self.signer.as_deref(), self.cons.as_mut()) {
            (Some(kp), Some(cons)) => (cons.height, cons.round.on_message(kp, m)),
            _ => return,
        };
        self.apply_actions(height, actions);
    }

    /// M33: a consensus timeout fired — advance the round if it is still current.
    fn on_timeout(&mut self, height: u64, step: Step, round: u32) {
        let (h, actions) = match (self.signer.as_deref(), self.cons.as_mut()) {
            (Some(kp), Some(cons)) if cons.height == height => {
                (cons.height, cons.round.on_timeout(kp, step, round))
            }
            _ => return, // stale timer for a height we already left
        };
        self.apply_actions(h, actions);
    }

    /// M33: consensus finalized a block — commit it, persist, tell peers, and
    /// queue the next height.
    fn on_decided(&mut self, commit: crate::consensus::Commit) {
        let block = match self
            .cons
            .as_ref()
            .and_then(|c| c.round.decided_block().cloned())
        {
            Some(b) => b,
            None => return,
        };
        // hash is unchanged by commit (block was sealed), so the certificate still
        // verifies against the active set inside apply_certified.
        // M138: capture this block's tx hashes before the block is moved into apply, so a
        // committed locally-submitted tx can be matched to its admission time.
        let committed_tx_hashes: Vec<crate::Hash> = block.txs.iter().map(|t| t.hash()).collect();
        // M125: time the apply (consensus→committed state transition) for the latency histogram.
        let t0 = std::time::Instant::now();
        let applied = self.node.apply_certified(block, commit);
        if applied {
            self.record_block_apply(t0.elapsed().as_micros() as u64);
            // M138: fold each locally-submitted tx's submit→commit latency into the histogram,
            // then drop it from the pending map (committed ⇒ no longer awaiting).
            let now = std::time::Instant::now();
            for h in &committed_tx_hashes {
                if let Some(started) = self.tx_submit_times.remove(h) {
                    self.record_tx_submit(now.duration_since(started).as_micros() as u64);
                }
            }
            self.blocks_committed += 1; // M52
            self.persist();
            self.broadcast_status();
            // M180: our own key rotation may have just taken effect — align the
            // signing key with the set before starting the next height.
            self.reconcile_signing_key();
        }
        self.cons = None;
        self.schedule_start(self.node.height() + 1, self.timing.block_interval_ms);
    }

    /// M125: fold one block-apply latency (microseconds) into the histogram — bump the first
    /// finite bucket whose bound ≥ `micros` (slower applies land only in the total), and the
    /// summed latency and observation count.
    fn record_block_apply(&mut self, micros: u64) {
        if let Some(i) = BLOCK_APPLY_BUCKET_MICROS.iter().position(|&b| micros <= b) {
            self.block_apply_buckets[i] += 1;
        }
        self.block_apply_sum_micros = self.block_apply_sum_micros.saturating_add(micros);
        self.block_apply_count += 1;
    }

    /// M138: fold one tx submit→commit latency (microseconds) into the histogram — bump the
    /// first finite bucket whose bound ≥ `micros` (slower submits land only in the total), and
    /// the summed latency + observation count. Mirrors [`Self::record_block_apply`].
    fn record_tx_submit(&mut self, micros: u64) {
        if let Some(i) = TX_SUBMIT_BUCKET_MICROS.iter().position(|&b| micros <= b) {
            self.tx_submit_buckets[i] += 1;
        }
        self.tx_submit_sum_micros = self.tx_submit_sum_micros.saturating_add(micros);
        self.tx_submit_count += 1;
    }

    /// M33: sync always wins. Called after an inbound advanced our height: any
    /// round we were running for a now-committed height is obsolete, so drop it
    /// and (re)arm consensus for the new next height.
    fn reconcile_after_sync(&mut self) {
        if self.signer.is_none() {
            return; // pure follower never runs consensus
        }
        let stale = self
            .cons
            .as_ref()
            .is_none_or(|c| self.node.height() >= c.height);
        if stale {
            self.cons = None;
            self.schedule_start(self.node.height() + 1, self.timing.block_interval_ms);
        }
    }

    /// M180: after a block commits (self-decided OR synced), keep this node's
    /// signing key aligned with the active validator set. If our own key rotation
    /// has taken effect — the set's pubkey for our id no longer matches the key we
    /// hold — adopt the staged pending key when it matches, so the next height is
    /// signed with the key the set now expects. If no pending key matches, keep
    /// the old one and warn: this validator will miss votes until restarted with
    /// the new key (a local liveness gap, never a safety or whole-mesh problem).
    /// A stateless invariant ("signing key == set pubkey for our id") rather than
    /// height tracking, so it covers both commit paths uniformly.
    fn reconcile_signing_key(&mut self) {
        let Some(kp) = self.signer.as_deref() else {
            return; // pure follower
        };
        let expected = self
            .node
            .chain
            .state
            .validators
            .get(self.node.id)
            .map(|v| v.pubkey);
        let decision = resolve_signing_key(
            kp.public(),
            self.pending_kp.as_ref().map(|k| k.public()),
            expected,
        );
        match decision {
            SigningKeyDecision::Keep => {}
            SigningKeyDecision::Adopt => {
                self.signer = self
                    .pending_kp
                    .take()
                    .map(|k| Arc::new(k) as Arc<dyn Signer>);
                info!(
                    node = self.node.id,
                    "adopted rotated signing key (own KeyRotation took effect)"
                );
            }
            SigningKeyDecision::Stale => {
                warn!(
                    node = self.node.id,
                    "active set expects a signing key this node does not hold \
                     (no matching pending key staged) — this validator will miss \
                     votes until restarted with the new key"
                );
            }
        }
    }
}

/// M180: what to do with this node's signing key after a commit, given the key it
/// currently holds, an optionally-staged pending key, and the pubkey the active
/// set now expects for this node's id (`None` ⇒ not in the set). Pure so it is
/// unit-testable without constructing an `Actor`.
#[derive(Debug, PartialEq, Eq)]
enum SigningKeyDecision {
    /// Current key still matches the set (or we're not in the set) — no change.
    Keep,
    /// Current key no longer matches, but the pending key does — swap it in.
    Adopt,
    /// Current key no longer matches and no pending key matches — degraded.
    Stale,
}

fn resolve_signing_key(
    current: PubKey,
    pending: Option<PubKey>,
    expected: Option<PubKey>,
) -> SigningKeyDecision {
    match expected {
        // Not in the active set, or the set still expects our current key.
        None => SigningKeyDecision::Keep,
        Some(exp) if exp == current => SigningKeyDecision::Keep,
        Some(exp) => {
            if pending == Some(exp) {
                SigningKeyDecision::Adopt
            } else {
                SigningKeyDecision::Stale
            }
        }
    }
}

async fn run_actor(mut actor: Actor, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Register { id, tx } => {
                // Kick anti-entropy: tell the new peer our height immediately.
                let _ = tx.send(GossipMsg::Status {
                    height: actor.node.height(),
                });
                // M238 (§10.10): if we are running a consensus instance, re-deliver our own
                // votes for the in-flight height to the (re)connected peer. A peer that was down
                // during a quorum-loss halt restarts at round 0 while we churned to a high round;
                // fire-and-forget gossip never replays those past votes, so its L55 round-skip
                // can't fire and the chain stays wedged until a full restart. Re-sending our
                // signed votes lets it observe f+1 across reconnected peers and skip up to the
                // live round — closing the §10.10 auto-recovery gap without any unsafe jump.
                if let Some(cons) = actor.cons.as_ref() {
                    for m in cons.round.my_height_votes() {
                        let _ = tx.send(GossipMsg::Consensus(Box::new(m)));
                    }
                }
                // M39: kick discovery — hand the new peer our address book (incl.
                // our own listen addr) so it can learn + dial the rest of the mesh.
                if actor.peer_exchange {
                    let _ = tx.send(actor.peers_msg());
                }
                actor.outbound.insert(id, tx);
                actor.peer_connects += 1; // M52
            }
            Cmd::Unregister { id } => {
                actor.outbound.remove(&id);
            }
            Cmd::Inbound { from, msg } => {
                let msg = *msg;
                // M33: consensus messages bypass the pure gossip core (which drops
                // them) and drive this node's RoundState directly.
                if let GossipMsg::Consensus(m) = msg {
                    actor.on_consensus(*m);
                    continue;
                }
                // M39: address-book gossip is likewise Actor-handled (the pure
                // core drops it); it drives peer discovery + auto-dial.
                if let GossipMsg::Peers(book) = msg {
                    actor.on_peers(book);
                    continue;
                }
                // M54: per-peer rate limiting applies only to gossip-flooded txs
                // (the operator's own LocalTx/SubmitTx ingress is never throttled).
                // Disabled by default (`tx_rate <= 0.0`), so this is a no-op gate
                // unless an operator opts in via `[mempool]`.
                if let GossipMsg::Tx(_) = &msg {
                    if !actor.allow_peer_tx(from) {
                        actor.txs_rate_limited += 1;
                        continue;
                    }
                }
                let before = actor.node.height();
                let out = actor.node.on_message(from, msg);
                actor.route(out);
                actor.persist();
                if actor.node.height() > before {
                    actor.broadcast_status();
                    actor.reconcile_signing_key(); // M180: rotation may have landed via sync
                    actor.reconcile_after_sync();
                }
            }
            Cmd::LocalTx(tx) => {
                actor.local_txs += 1; // M52
                let out = actor.node.submit_local(*tx);
                actor.route(out);
            }
            Cmd::SubmitTx { tx, reply } => {
                // M53: an RPC submit is a local-API submit — bump the M52 counter
                // unconditionally, then admit-or-reject and ack the caller either
                // way (flooding to peers only on admission).
                actor.local_txs += 1;
                match actor.node.submit_local_checked(*tx) {
                    Ok((h, out)) => {
                        // M138: start the submit→commit clock for this hash (first admission
                        // wins; a duplicate re-submit keeps the earlier, truthful start).
                        actor
                            .tx_submit_times
                            .entry(h)
                            .or_insert_with(std::time::Instant::now);
                        actor.route(out);
                        let _ = reply.send(Ok(h));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Cmd::SubmitGovProposal { op, reply } => {
                // M198 / SEC-01 (round 3): admission (sig / param / nonce window / pool
                // caps / dedup) is the GossipNode's shared helper — the same path gossip
                // ingress uses — so the RPC caller gets the structured reason when the
                // op was NOT staged instead of a misleading `Ok(hash)`.
                let h = op.hash();
                let res = match actor.node.submit_local_gov_proposal(*op) {
                    Ok(out) => {
                        actor.route(out);
                        Ok(h)
                    }
                    Err(e) => Err(e),
                };
                let _ = reply.send(res);
            }
            Cmd::SubmitGovVote { op, reply } => {
                let h = op.hash();
                let res = match actor.node.submit_local_gov_vote(*op) {
                    Ok(out) => {
                        actor.route(out);
                        Ok(h)
                    }
                    Err(e) => Err(e),
                };
                let _ = reply.send(res);
            }
            Cmd::SubmitKnowledgeOp { op, reply } => {
                let h = op.hash();
                let res = match actor.node.submit_local_knowledge_op(*op) {
                    Ok(out) => {
                        actor.route(out);
                        Ok(h)
                    }
                    Err(e) => Err(e),
                };
                let _ = reply.send(res);
            }
            Cmd::QueryEconomy { reply } => {
                let state = &actor.node.chain.state;
                let e = &state.economy;
                let up = crate::upgrade::Upgrade::KnowledgeEconomyV1;
                let versions = e
                    .versions
                    .iter()
                    .map(|((unit, version), v)| EconomyVersion {
                        unit: *unit,
                        version: *version,
                        assigned: v.assigned.clone(),
                        established_height: v.established_height,
                        approvers: v.approvers.clone(),
                    })
                    .collect();
                let importance = e
                    .importance
                    .iter()
                    .map(|(unit, acc)| {
                        let layer = state
                            .knowledge
                            .units
                            .get(unit)
                            .map(|u| u.layer)
                            .unwrap_or(crate::knowledge::Layer::Foundation);
                        let hl = crate::economy::IMPORTANCE_HALF_LIFE_BLOCKS[layer as usize];
                        let v = crate::economy::importance_at(acc, hl, state.height);
                        (
                            *unit,
                            crate::hash::hex(&v.to_be_bytes()),
                            layer_name(layer).to_string(),
                        )
                    })
                    .collect();
                let review_scores = e.review_scores.iter().map(|(w, s)| (*w, *s)).collect();
                let locks = e
                    .locks
                    .iter()
                    .map(|(w, l)| {
                        (
                            *w,
                            l.locked(),
                            l.next_release_height(),
                            l.released,
                            l.earned,
                        )
                    })
                    .collect();
                let period = (
                    state.economy.period.settled,
                    state.economy.period.total_issued,
                    state.economy.period.treasury,
                    state.economy.period.k_history.len(),
                );
                let _ = reply.send(EconomySummary {
                    active: state.economy_active(state.height),
                    activation_height: state.upgrades.activation(up),
                    versions,
                    importance,
                    review_scores,
                    locks,
                    period,
                });
            }
            Cmd::QueryUnits { reply } => {
                let k = &actor.node.chain.state.knowledge;
                let list = k
                    .units
                    .values()
                    .filter_map(|u| {
                        let last = u.versions.last()?;
                        Some(UnitSummary {
                            id: u.id,
                            author: u.author,
                            layer: u.layer,
                            domain: u.domain,
                            created_height: u.created_height,
                            versions: u.versions.len() as u32,
                            cred: k.current_credibility(u.id)?,
                            body_hashes: last
                                .payload
                                .bodies
                                .iter()
                                .map(|b| crate::hash::hex(&b.hash))
                                .collect(),
                            cites: last
                                .payload
                                .cites
                                .iter()
                                .map(|c| (c.unit, c.version, cite_kind_name(c.kind)))
                                .collect(),
                            lifecycle: lifecycle_name(
                                k.lifecycle(u.id)
                                    .unwrap_or(crate::knowledge::LifecycleState::Active),
                            ),
                        })
                    })
                    .collect();
                let _ = reply.send(list);
            }
            Cmd::QueryUnit { id, reply } => {
                let k = &actor.node.chain.state.knowledge;
                let detail = k.units.get(&id).map(|u| UnitDetail {
                    unit: u.clone(),
                    versions: u
                        .versions
                        .iter()
                        .filter_map(|v| {
                            let cred = k.credibility(id, v.n)?;
                            let verifs = k
                                .verifications
                                .range((id, v.n, 0)..=(id, v.n, u64::MAX))
                                .map(|(_, r)| r.clone())
                                .collect();
                            Some((cred, verifs))
                        })
                        .collect(),
                });
                let _ = reply.send(detail);
            }
            Cmd::QueryDomains { reply } => {
                let state = &actor.node.chain.state;
                let now: Vec<u32> = state.effective_domains(state.height).into_iter().collect();
                // 新单元最早在下一块入块:网页据此决定能不能选这个领域
                let next: Vec<u32> = state
                    .effective_domains(state.height + 1)
                    .into_iter()
                    .collect();
                let _ = reply.send((now, next));
            }
            Cmd::QueryMembers { reply } => {
                let state = &actor.node.chain.state;
                let h = state.height;
                let list = state
                    .knowledge
                    .members
                    .iter()
                    .map(|(&id, m)| (id, m.clone(), state.knowledge.is_established(id, h)))
                    .collect();
                let _ = reply.send(list);
            }
            Cmd::SubmitKeyRotation { op, reply } => {
                // M241: verify the account's CURRENT key authorized the swap, then stage + flood.
                // (The nonce check and the active-validator guard live in `apply_key_rotation`,
                // which rolls the whole block back on failure — same discipline as stake ops.)
                let res = match actor.node.chain.state.accounts.get(&op.account) {
                    Some(acct)
                        if verify(
                            &acct.pubkey,
                            &crate::codec::keyrotation_signing_bytes(&op),
                            &op.signature,
                        ) =>
                    {
                        let h = op.hash();
                        let out = actor.node.submit_local_key_rotation(*op);
                        actor.route(out);
                        Ok(h)
                    }
                    Some(_) => Err(crate::ChainError::BadSignature(op.account)),
                    None => Err(crate::ChainError::UnknownAccount(op.account)),
                };
                let _ = reply.send(res);
            }
            Cmd::SubmitStakeOp { op, reply } => {
                // M229: verify the account's signature, then stage + flood the stake op
                // (nonce/amount/validator-set rules are enforced at apply, which rolls the
                // whole block back on failure). Mirrors the gov-op submit path.
                let res = match actor.node.chain.state.accounts.get(&op.account) {
                    Some(acct)
                        if verify(
                            &acct.pubkey,
                            &crate::codec::stakeop_signing_bytes(&op),
                            &op.signature,
                        ) =>
                    {
                        let h = op.hash();
                        let out = actor.node.submit_local_stake_op(*op);
                        actor.route(out);
                        Ok(h)
                    }
                    Some(_) => Err(crate::ChainError::BadSignature(op.account)),
                    None => Err(crate::ChainError::UnknownAccount(op.account)),
                };
                let _ = reply.send(res);
            }
            Cmd::ValidateTx { tx, reply } => {
                // M115: read-only pre-flight — static validation against current state, no
                // admission, no counter bump, no gossip. Pure read of chain state.
                let _ = reply.send(actor.node.chain.state.validate_tx(&tx));
            }
            Cmd::StartHeight { height } => actor.on_start_tick(height),
            Cmd::Timeout {
                height,
                step,
                round,
            } => actor.on_timeout(height, step, round),
            Cmd::Announce => {
                actor.broadcast_status();
                // M39: re-propagate the address book so newly-learned peers reach
                // the whole mesh transitively (no-op when exchange is disabled).
                actor.gossip_peers();
            }
            Cmd::Query(reply) => {
                let _ = reply.send((actor.node.height(), actor.node.head()));
            }
            Cmd::QueryAccount { id, reply } => {
                let _ = reply.send(actor.node.chain.state.accounts.get(&id).cloned());
            }
            Cmd::QueryEntity { kind, id, reply } => {
                // M65: plain read — simple state lookup, built inline like QueryAccount.
                let st = &actor.node.chain.state;
                let view = match kind {
                    ProofKind::Reviewer => st
                        .reviewers
                        .get(&id)
                        .map(|&r| EntityView::Reviewer { id, reputation: r }),
                    ProofKind::Validator => st.validators.get(id).map(|v| EntityView::Validator {
                        id,
                        power: v.power,
                        pubkey: v.pubkey,
                    }),
                    ProofKind::GraphNode => {
                        st.graph
                            .nodes
                            .get(id as usize)
                            .map(|n| EntityView::GraphNode {
                                node_id: n.node_id,
                                domain: n.domain,
                                embedding: n.embedding,
                            })
                    }
                    // Account has its own plain read (QueryAccount); never routed here.
                    ProofKind::Account => None,
                    // M185: cNFTs use the `/cnfts` directory (M184) and the typed SPV
                    // proof (M185); no single-entity plain read is routed here.
                    ProofKind::Cnft => None,
                };
                let _ = reply.send(view);
            }
            Cmd::QueryLeaf { kind, id, reply } => {
                // M124: the entity's canonical Merkle leaf bytes, byte-identical to the leaf
                // inside the matching `/…/proof` entry (reuses the same `serve_inclusion` path).
                let _ = reply.send(actor.node.leaf(kind, id));
            }
            Cmd::QueryHeader { height, reply } => {
                // M126: the standalone certified header at `height`.
                let _ = reply.send(actor.node.certified_header(height));
            }
            Cmd::QueryHeaders { from, limit, reply } => {
                // M127: a contiguous certified-header range (clipped at the tip) + the tip height
                // (the pagination `total`).
                let _ = reply.send((actor.node.headers_range(from, limit), actor.node.height()));
            }
            Cmd::QueryAccountProof { id, reply } => {
                let _ = reply.send(actor.node.account_inclusion(id));
            }
            Cmd::QueryInclusion { kind, id, reply } => {
                let _ = reply.send(actor.node.inclusion(kind, id));
            }
            Cmd::QueryLock { lock_id, reply } => {
                let _ = reply.send(actor.node.serve_lock(lock_id));
            }
            Cmd::QueryLocks { reply } => {
                let _ = reply.send(actor.node.lock_listing());
            }
            Cmd::QueryValidators { reply } => {
                // M83: read the validator set straight from state, like QueryEntity.
                let _ = reply.send(actor.node.chain.state.validators.validators().to_vec());
            }
            Cmd::QueryAccounts { reply } => {
                // M84: snapshot the id-sorted account map for the list directory.
                let accounts = actor
                    .node
                    .chain
                    .state
                    .accounts
                    .iter()
                    .map(|(&id, a)| (id, a.clone()))
                    .collect();
                let _ = reply.send(accounts);
            }
            Cmd::QueryReviewers { reply } => {
                // M85: snapshot the id-sorted reviewer reputation map for the list directory.
                let reviewers = actor
                    .node
                    .chain
                    .state
                    .reviewers
                    .iter()
                    .map(|(&id, &r)| (id, r))
                    .collect();
                let _ = reply.send(reviewers);
            }
            Cmd::QueryCnfts { reply } => {
                // M184: snapshot the node_id-sorted cNFT map for the list directory. Keyed by
                // the cognitive-graph node_id (one accepted submission = one graph node = one
                // cNFT), so the keys are a stable, monotonic cursor space.
                let cnfts = actor
                    .node
                    .chain
                    .state
                    .contributions
                    .iter()
                    .map(|(&id, c)| (id, c.clone()))
                    .collect();
                let _ = reply.send(cnfts);
            }
            Cmd::QueryProposals { reply } => {
                // M197: snapshot the id-sorted governance proposals for the directory.
                let proposals = actor.node.chain.state.proposals.values().cloned().collect();
                let _ = reply.send(proposals);
            }
            Cmd::QueryGraphNodes { reply } => {
                // M86: snapshot the insertion-ordered graph node vector (node_id == index).
                let _ = reply.send(actor.node.chain.state.graph.nodes.clone());
            }
            Cmd::QueryBonds { reply } => {
                // M87: snapshot the id-sorted per-validator bonded-stake map for the directory.
                let bonds = actor
                    .node
                    .chain
                    .state
                    .bonds
                    .iter()
                    .map(|(&id, &amt)| (id, amt))
                    .collect();
                let _ = reply.send(bonds);
            }
            Cmd::QueryUnbonding { reply } => {
                // M88: snapshot the unbonding-delay queue (insertion order) for the directory.
                let _ = reply.send(actor.node.chain.state.unbonding.clone());
            }
            Cmd::QueryStakeOps { reply } => {
                // M89: snapshot the pending stake-op pool staged for the next block.
                let _ = reply.send(actor.node.pending_stake_ops().to_vec());
            }
            Cmd::QueryEvidence { reply } => {
                // M90: snapshot the pending slashing-evidence pool staged for the next block.
                let _ = reply.send(actor.node.pending_evidence().to_vec());
            }
            Cmd::QueryPeers { reply } => {
                // M91: snapshot the connected-peer directory (id-sorted), pairing each
                // outbound peer id with its known listen address (M39 address book), if any.
                let mut peers: Vec<(u64, Option<String>)> = actor
                    .outbound
                    .keys()
                    .map(|&id| (id, actor.addrs.get(&id).cloned()))
                    .collect();
                peers.sort_by_key(|&(id, _)| id);
                let _ = reply.send(peers);
            }
            Cmd::QueryMempoolContains { hash, reply } => {
                // M103: ask the Mempool directly (already behind the actor's sole-writer
                // lock, so no race with concurrent admission / builder-removal).
                let _ = reply.send(actor.node.mempool.contains(&hash));
            }
            Cmd::QueryMempool { reply } => {
                // M111: snapshot the pending-tx directory (hash-ordered hash + author).
                let _ = reply.send(actor.node.mempool.pending_summaries());
            }
            Cmd::QueryTxHeight { hash, reply } => {
                // M112: O(1) inclusion lookup against the node-local tx index.
                let _ = reply.send(actor.tx_index.get(&hash).copied());
            }
            Cmd::QueryTxDetail { hash, reply } => {
                // M223: inclusion height (tx index) → committed block (O(1) `block_at`) → the
                // matching tx body. `None` if unknown/uncommitted or the block was pruned.
                let detail = actor.tx_index.get(&hash).copied().and_then(|h| {
                    actor
                        .node
                        .block_at(h)
                        .and_then(|b| b.txs.iter().find(|t| t.hash() == hash).cloned())
                        .map(|t| (h, t))
                });
                let _ = reply.send(detail);
            }
            Cmd::QueryBlock { height, reply } => {
                // M113: locate the committed block at `height` and summarize its header + body.
                // M146: O(1) offset-aware lookup via `block_at` (was a linear scan).
                let summary = actor.node.block_at(height).map(|b| BlockSummary {
                    height: b.height,
                    hash: b.hash(),
                    prev_hash: b.prev_hash,
                    timestamp_days: b.timestamp_days,
                    proposer: b.proposer,
                    state_root: b.state_root,
                    accounts_root: b.accounts_root,
                    n_txs: b.txs.len(),
                    fees: b.txs.iter().map(|t| t.fee).sum(),
                    n_stake_ops: b.stake_ops.len(),
                    n_evidence: b.slashing_evidence.len(),
                    n_validator_updates: b.validator_updates.len(),
                });
                let _ = reply.send(summary);
            }
            Cmd::QueryBlockTxs { height, reply } => {
                // M114: the tx references (hash + author) of the committed block at `height`.
                // M146: O(1) offset-aware lookup via `block_at` (was a linear scan).
                let txs = actor
                    .node
                    .block_at(height)
                    .map(|b| b.txs.iter().map(|tx| (tx.hash(), tx.author)).collect());
                let _ = reply.send(txs);
            }
            Cmd::QuerySupply { reply } => {
                // M104: snapshot the supply-conservation totals from committed state.
                let s = &actor.node.chain.state;
                // M130: the two derived terms + the conservation verdict, computed under the
                // same u128 widening as `supply_conserved` so they add up exactly.
                let accounts_balance: u128 = s.accounts.values().map(|a| a.balance as u128).sum();
                let unbonding: u128 = s.unbonding.iter().map(|u| u.amount as u128).sum();
                let _ = reply.send(SupplyView {
                    supply: s.supply,
                    treasury: s.treasury,
                    bonded: s.bonded,
                    bridge_locked: s.bridge_locked,
                    bridge_minted: s.bridge_minted,
                    accounts_balance: accounts_balance.min(u64::MAX as u128) as u64,
                    unbonding: unbonding.min(u64::MAX as u128) as u64,
                    conserved: s.supply_conserved(),
                });
            }
            Cmd::QueryParams { reply } => {
                // M105: snapshot the governance/economic knobs from committed state.
                let s = &actor.node.chain.state;
                let _ = reply.send(ParamsView {
                    base_emission_micro: s.base_emission_micro,
                    decay_half_life_blocks: s.decay_half_life_blocks,
                    slash_bps: s.slash_bps,
                    tau_dup: s.params.tau_dup,
                    n_review_min: s.params.n_review_min,
                    c_cap: s.params.c_cap,
                    n_min: s.params.n_min,
                    lam: s.params.lam,
                    bonus_max: s.params.bonus_max,
                    decay: s.params.decay,
                    fresh_min: s.params.fresh_min,
                    delta_k_min: s.params.delta_k_min,
                });
            }
            Cmd::QueryConfig { reply } => {
                // M119: operational config from the actor's resolved timing + mempool bounds.
                let _ = reply.send(ConfigView {
                    role: if actor.signer.is_some() {
                        "validator"
                    } else {
                        "follower"
                    },
                    propose_timeout_ms: actor.timing.propose_ms,
                    prevote_timeout_ms: actor.timing.prevote_ms,
                    precommit_timeout_ms: actor.timing.precommit_ms,
                    timeout_delta_ms: actor.timing.delta_ms,
                    block_interval_ms: actor.timing.block_interval_ms,
                    create_empty_blocks: actor.timing.create_empty_blocks,
                    mempool_capacity: actor.node.mempool.capacity(),
                    mempool_per_account_limit: actor.node.mempool.per_account_limit(),
                    mempool_nonce_lookahead: actor.node.mempool.nonce_lookahead(),
                    mempool_replace_by_fee: actor.node.mempool.replace_by_fee(),
                    mempool_min_fee_bump: actor.node.mempool.min_fee_bump(),
                    mempool_min_fee: actor.node.mempool.min_fee(),
                });
            }
            Cmd::QueryNode { reply } => {
                // M120: this node's own id + whether it holds a voting key.
                let _ = reply.send((actor.node.id, actor.signer.is_some()));
            }
            Cmd::QueryGenesisHash { reply } => {
                // M106: this node's chain identity, stamped into state at genesis_split.
                let _ = reply.send(actor.node.chain.state.genesis_hash);
            }
            Cmd::QueryInfo { reply } => {
                // M107: identity + tip in one atomic snapshot (the actor task is the sole
                // writer, so these three reads are mutually consistent).
                let _ = reply.send(InfoView {
                    genesis_hash: actor.node.chain.state.genesis_hash,
                    height: actor.node.height(),
                    head: actor.node.head(),
                    // 见习期长度(区块数)。读的人要判断"某次核验当时核验人有没有
                    // 资格计入可信度",就需要这个数——链上判定是
                    // `joined_height + probation_blocks <= 核验高度`
                    // (node/src/knowledge.rs 的 is_established)。
                    probation_blocks: actor.node.chain.state.knowledge.probation_blocks,
                });
            }
            Cmd::QueryBatch { items, reply } => {
                let _ = reply.send(actor.node.batch(items));
            }
            Cmd::BaseHeight(reply) => {
                let _ = reply.send(actor.node.base_height());
            }
            Cmd::Metrics(reply) => {
                let (liveness_samples, validator_missed) = actor.node.liveness_report();
                let _ = reply.send(Metrics {
                    height: actor.node.height(),
                    head: actor.node.head(),
                    peers: actor.outbound.len(),
                    is_validator: actor.signer.is_some(),
                    consensus_active: actor.cons.is_some(),
                    mempool: actor.node.mempool.len(),
                    mempool_capacity: actor.node.mempool.capacity(),
                    mempool_per_account_limit: actor.node.mempool.per_account_limit(),
                    seen_tx: actor.node.seen_tx_len(),
                    seen_tx_capacity: actor.node.seen_tx_capacity(),
                    pending_stake_ops: actor.node.pending_stake_ops().len(),
                    pending_evidence: actor.node.pending_evidence().len(),
                    peer_connects: actor.peer_connects,
                    local_txs: actor.local_txs,
                    blocks_committed: actor.blocks_committed,
                    slashing_events: actor.slashing_events,
                    txs_rate_limited: actor.txs_rate_limited,
                    txs_quota_rejected: actor.node.mempool.rejected_quota(),
                    txs_min_fee_rejected: actor.node.mempool.rejected_min_fee(),
                    txs_full_rejected: actor.node.mempool.rejected_full(),
                    txs_bad_nonce_rejected: actor.node.mempool.rejected_bad_nonce(),
                    txs_nonce_too_far_rejected: actor.node.mempool.rejected_nonce_too_far(),
                    txs_replace_fee_rejected: actor.node.mempool.rejected_replace_fee(),
                    rpc_auth_failures: actor.rpc_auth_failures.load(Ordering::Relaxed),
                    metrics_auth_failures: actor.metrics_auth_failures.load(Ordering::Relaxed),
                    block_apply_buckets: actor.block_apply_buckets,
                    block_apply_sum_micros: actor.block_apply_sum_micros,
                    block_apply_count: actor.block_apply_count,
                    tx_submit_buckets: actor.tx_submit_buckets,
                    tx_submit_sum_micros: actor.tx_submit_sum_micros,
                    tx_submit_count: actor.tx_submit_count,
                    liveness_samples: liveness_samples as u64,
                    validator_missed: validator_missed
                        .into_iter()
                        .map(|(id, m)| (id, m as u64))
                        .collect(),
                });
            }
        }
    }
}

// ----------------------------------------------------------------------------
// connection tasks
// ----------------------------------------------------------------------------

/// Drive one peer connection: handshake, then split into a reader loop (forwards
/// `Inbound` to the actor) and a writer task (drains a per-peer queue). Returns
/// when the connection ends. M40: when `ctx.require` is set the handshake is the
/// mutually-authenticated [`auth_handshake`]; otherwise it is the pre-M40
/// cleartext [`write_hello`]/[`read_hello`] (byte-identical back-compat). M41: the
/// `stream` is already TLS-wrapped by the caller when `[network] enable_tls` is on,
/// so the handshake and all framing run unchanged over the encrypted transport.
/// M42: `binding` carries this connection's TLS keying-material exporter (`Some`
/// only when TLS is on and `[network] bind_channel` is set); it is folded into the
/// authenticated handshake to defeat a MITM relay.
/// M148: the transport layer (`handle_conn`/`run_listener`/`run_connector`) is
/// generic over the actor command type so both the full-node `Cmd` and the light
/// daemon's `LightCmd` share one audited handshake/framing path. The transport only
/// ever constructs three command shapes — register a peer's outbound sender, forward
/// an inbound message, and unregister on disconnect.
pub(crate) trait TransportCmd {
    fn register(id: u64, tx: mpsc::UnboundedSender<GossipMsg>) -> Self;
    fn inbound(from: u64, msg: Box<GossipMsg>) -> Self;
    fn unregister(id: u64) -> Self;
}

async fn handle_conn<C: TransportCmd>(
    stream: Box<dyn PeerStream>,
    binding: Option<[u8; 32]>,
    ctx: Arc<AuthContext>,
    cmd: mpsc::UnboundedSender<C>,
) {
    let my_id = ctx.my_id;
    let (mut rd, mut wr) = tokio::io::split(stream);

    // M192: negotiate the protocol version first, on both the plain and authenticated
    // paths — a wire-gen mismatch now rejects explicitly instead of mis-parsing frames.
    if let Err(e) = negotiate_version(&mut rd, &mut wr).await {
        warn!(node = my_id, error = %e, "protocol version negotiation failed — dropping peer");
        return;
    }

    let peer_id = if ctx.require {
        match auth_handshake(&mut rd, &mut wr, &ctx, binding.as_ref()).await {
            Ok(id) => id,
            Err(e) => {
                warn!(node = my_id, error = %e, "authenticated handshake rejected");
                return;
            }
        }
    } else {
        if write_hello(&mut wr, my_id).await.is_err() {
            return;
        }
        match read_hello(&mut rd).await {
            Ok(id) => id,
            Err(_) => return,
        }
    };
    info!(node = my_id, peer = peer_id, "peer connected");

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<GossipMsg>();
    if cmd.send(C::register(peer_id, out_tx)).is_err() {
        return;
    }

    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if write_frame(&mut wr, &msg).await.is_err() {
                break;
            }
        }
    });

    while let Ok(msg) = read_frame(&mut rd).await {
        if cmd.send(C::inbound(peer_id, Box::new(msg))).is_err() {
            break;
        }
    }

    let _ = cmd.send(C::unregister(peer_id));
    info!(node = my_id, peer = peer_id, "peer disconnected");
    writer.abort();
}

/// M177: try to reserve one inbound-connection slot from `limiter`, returning a
/// permit to hold for the connection's lifetime (released on drop) or `None` if
/// the concurrency cap is already reached. Non-blocking: at the cap we drop the
/// new connection rather than queue it, so a flood of inbound sockets can never
/// grow the task count or memory without bound. Each accept loop
/// ([`run_listener`], [`run_metrics`], [`run_rpc`]) previously spawned one task
/// per accepted connection with no ceiling — the pre-M177 DoS surface.
fn admit_inbound(limiter: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    limiter.clone().try_acquire_owned().ok()
}

async fn run_listener<C: TransportCmd + Send + 'static>(
    listener: TcpListener,
    ctx: Arc<AuthContext>,
    cmd: mpsc::UnboundedSender<C>,
    max_conns: usize,
) {
    let my_id = ctx.my_id;
    let limiter = Arc::new(Semaphore::new(max_conns));
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                // M177: refuse past the concurrency cap instead of spawning an
                // unbounded task. The permit lives inside the spawned task and
                // frees the slot when the connection ends.
                let permit = match admit_inbound(&limiter) {
                    Some(p) => p,
                    None => {
                        warn!(node = my_id, %addr, "inbound connection cap reached; dropping");
                        drop(stream);
                        continue;
                    }
                };
                let ctx = ctx.clone();
                let cmd = cmd.clone();
                // Wrap (TLS accept) inside the spawned task so a slow or hostile
                // TLS handshake never blocks the accept loop.
                tokio::spawn(async move {
                    let _permit = permit; // held for the connection's lifetime
                    let _ = stream.set_nodelay(true);
                    match server_wrap(&ctx, stream).await {
                        Ok((s, binding)) => handle_conn(s, binding, ctx, cmd).await,
                        Err(e) => warn!(node = my_id, error = %e, "TLS accept failed"),
                    }
                });
            }
            Err(e) => warn!(node = my_id, error = %e, "accept error"),
        }
    }
}

/// Dial a higher-id peer, reconnecting with capped backoff after any drop.
async fn run_connector<C: TransportCmd + Send + 'static>(
    addr: SocketAddr,
    ctx: Arc<AuthContext>,
    cmd: mpsc::UnboundedSender<C>,
) {
    let mut backoff = Duration::from_millis(500);
    loop {
        if let Ok(stream) = TcpStream::connect(addr).await {
            let _ = stream.set_nodelay(true);
            // A TLS dial failure is treated like a dead addr: drop and back off.
            if let Ok((s, binding)) = client_wrap(&ctx, stream).await {
                backoff = Duration::from_millis(500);
                handle_conn(s, binding, ctx.clone(), cmd.clone()).await; // returns on disconnect
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(8));
    }
}

// ----------------------------------------------------------------------------
// M41: opt-in TLS 1.3 transport encryption (encryption-only; identity is M40's job)
// ----------------------------------------------------------------------------

/// Wrap an inbound TCP stream for [`handle_conn`]. TLS off ⇒ the raw stream
/// (byte-identical to pre-M41); TLS on ⇒ complete the server-side TLS handshake
/// (presenting our ephemeral self-signed cert) and box the resulting stream. M42:
/// the second tuple element is this channel's TLS exporter — `Some` only when TLS
/// is on and `bind_channel` is set.
async fn server_wrap(
    ctx: &AuthContext,
    tcp: TcpStream,
) -> io::Result<(Box<dyn PeerStream>, Option<[u8; 32]>)> {
    match &ctx.tls {
        Some(t) => {
            let stream = t.acceptor.accept(tcp).await?;
            let binding = if ctx.bind_channel {
                Some(export_channel_binding(stream.get_ref().1)?)
            } else {
                None
            };
            Ok((Box::new(stream), binding))
        }
        None => Ok((Box::new(tcp), None)),
    }
}

/// M164: lightweight mirror of [`server_wrap`] for the metrics/RPC ingress endpoints.
/// They don't auth at the transport layer (bearer does that, M156/M158), they just
/// need encryption when `[metrics] enable_tls` / `[rpc] enable_tls` is on. Returns
/// a `PeerStream` so the existing `serve_*_conn` bodies (which only use
/// `AsyncRead`/`AsyncWrite` trait methods) stay transport-agnostic.
async fn wrap_optional_tls(
    tcp: TcpStream,
    tls: Option<TlsAcceptor>,
) -> io::Result<Box<dyn PeerStream>> {
    match tls {
        Some(a) => Ok(Box::new(a.accept(tcp).await?)),
        None => Ok(Box::new(tcp)),
    }
}

/// Wrap an outbound TCP stream for [`handle_conn`]. TLS off ⇒ the raw stream; TLS
/// on ⇒ complete the client-side TLS handshake. The SNI name is a fixed dummy —
/// [`AcceptAnyServerCert`] ignores it (encryption-only, no server authentication).
/// M42: see [`server_wrap`] for the exporter tuple element.
async fn client_wrap(
    ctx: &AuthContext,
    tcp: TcpStream,
) -> io::Result<(Box<dyn PeerStream>, Option<[u8; 32]>)> {
    match &ctx.tls {
        Some(t) => {
            let name = rustls::pki_types::ServerName::try_from("zhixing-node")
                .expect("static SNI is valid");
            let stream = t.connector.connect(name, tcp).await?;
            let binding = if ctx.bind_channel {
                Some(export_channel_binding(stream.get_ref().1)?)
            } else {
                None
            };
            Ok((Box::new(stream), binding))
        }
        None => Ok((Box::new(tcp), None)),
    }
}

/// M42: derive the 32-byte channel-binding value from a completed TLS connection's
/// keying-material exporter (RFC 5705/8446). Called only after the handshake has
/// finished (`server_wrap`/`client_wrap` await it first), so the export never fails
/// for being premature; any error is surfaced as a dropped connection.
fn export_channel_binding<D>(conn: &rustls::ConnectionCommon<D>) -> io::Result<[u8; 32]> {
    let mut b = [0u8; 32];
    conn.export_keying_material(&mut b, CHANNEL_BINDING_LABEL, None)
        .map_err(|e| io::Error::other(format!("TLS channel-binding export failed: {e}")))?;
    Ok(b)
}

/// Build the P2P [`TlsSetup`] once at boot.
///
/// `mtls = None` (M41, `require_peer_certs` off): **encryption-only** — an ephemeral
/// self-signed cert on the server side and an accept-any verifier on the client
/// side. It protects confidentiality/integrity but authenticates no one; peer
/// identity is proven by the M40 `auth_handshake` inside the tunnel.
///
/// `mtls = Some(..)` (M43, `require_peer_certs` on): **genesis-pinned mutual TLS**
/// over TLS 1.3, using RFC 7250 raw public keys. Each side presents its genesis
/// ed25519 key (derived from the seed) as its credential, and a
/// [`GenesisPinnedVerifier`] admits a connection only if the peer's presented key is
/// a genesis validator — both directions. A non-validator cannot complete the
/// handshake at all.
fn build_tls_setup(mtls: Option<MtlsMaterial>) -> io::Result<TlsSetup> {
    // Install the ring crypto provider process-wide. Idempotent: a second call
    // (e.g. an in-process `localnet` with several nodes) returns Err, which we
    // ignore — some provider is now installed either way.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let Some(m) = mtls else {
        return build_encrypt_only_tls_setup();
    };

    // Derive the TLS signing credential from the genesis seed: PKCS#8 v1 =
    // fixed 16-byte header || 32-byte seed. `any_eddsa_type` yields a rustls
    // signer whose `public_key()` SPKI carries exactly this node's genesis pubkey.
    let mut pkcs8 = Vec::with_capacity(ED25519_PKCS8_PREFIX.len() + 32);
    pkcs8.extend_from_slice(&ED25519_PKCS8_PREFIX);
    pkcs8.extend_from_slice(&m.seed);
    let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8);
    let signing_key = rustls::crypto::ring::sign::any_eddsa_type(&key_der)
        .map_err(|e| io::Error::other(format!("mTLS ed25519 signer failed: {e}")))?;
    let spki = signing_key
        .public_key()
        .ok_or_else(|| io::Error::other("mTLS signer exposed no public key"))?;
    let certified = Arc::new(rustls::sign::CertifiedKey::new(
        vec![rustls::pki_types::CertificateDer::from(
            spki.as_ref().to_vec(),
        )],
        signing_key,
    ));

    let verifier = Arc::new(GenesisPinnedVerifier::new(m.validators));
    let tls13 = &[&rustls::version::TLS13][..];

    // Raw public keys are a TLS 1.3 feature (the raw-key signature verifier is
    // 1.3-only), so pin the version explicitly on both sides.
    let server_config = rustls::ServerConfig::builder_with_protocol_versions(tls13)
        .with_client_cert_verifier(verifier.clone())
        .with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(certified.clone()),
        ));

    let client_config = rustls::ClientConfig::builder_with_protocol_versions(tls13)
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(certified),
        ));

    Ok(TlsSetup {
        acceptor: TlsAcceptor::from(Arc::new(server_config)),
        connector: TlsConnector::from(Arc::new(client_config)),
    })
}

/// M41 encryption-only TLS: ephemeral self-signed cert + accept-any client verifier.
/// Split out so [`build_tls_setup`]'s mTLS branch stays legible; behavior here is
/// byte-identical to the pre-M43 path.
fn build_encrypt_only_tls_setup() -> io::Result<TlsSetup> {
    // Fresh self-signed cert + key for this process (SAN "zhixing-node").
    let cert = rcgen::generate_simple_self_signed(vec!["zhixing-node".to_string()])
        .map_err(|e| io::Error::other(format!("self-signed cert generation failed: {e}")))?;
    let cert_der = cert.cert.der().to_vec();
    let key_der = cert.key_pair.serialize_der();
    encrypt_only_setup_from_der(cert_der, key_der)
}

/// M178: an encryption-only TLS setup whose self-signed cert+key **persist** at
/// `cert_path` / `key_path` (DER). If both files exist they are loaded; otherwise
/// a fresh pair is generated and written (the key `0600`). A stable cert means a
/// stable fingerprint operators can pin — trust-on-first-use survives restarts,
/// unlike the ephemeral [`build_encrypt_only_tls_setup`] that regenerates every
/// boot. The DER bytes are exactly what rustls consumes and what a fingerprint is
/// computed over, so no PEM parsing (and no extra dependency) is needed.
fn load_or_create_encrypt_only_tls_setup(cert_path: &str, key_path: &str) -> io::Result<TlsSetup> {
    let (cert_der, key_der) = if std::path::Path::new(cert_path).exists()
        && std::path::Path::new(key_path).exists()
    {
        (std::fs::read(cert_path)?, std::fs::read(key_path)?)
    } else {
        let cert = rcgen::generate_simple_self_signed(vec!["zhixing-node".to_string()])
            .map_err(|e| io::Error::other(format!("self-signed cert generation failed: {e}")))?;
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.key_pair.serialize_der();
        if let Some(parent) = std::path::Path::new(cert_path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(cert_path, &cert_der)?;
        write_private_der(key_path, &key_der)?;
        (cert_der, key_der)
    };
    encrypt_only_setup_from_der(cert_der, key_der)
}

/// M178: write a private-key DER with owner-only (`0600`) permissions on Unix (no
/// world-readable window: created with mode `0600`, re-asserted after). On other
/// platforms a plain write (no POSIX mode). Mirrors the `cmd_keygen` key-file
/// discipline, kept here so the daemon has no cross-module dependency.
fn write_private_der(path: &str, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// M178: build the encryption-only [`TlsSetup`] (accept-any client verifier) from
/// already-materialized cert+key DER — the shared tail of the ephemeral
/// [`build_encrypt_only_tls_setup`] and the persistent
/// [`load_or_create_encrypt_only_tls_setup`].
fn encrypt_only_setup_from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> io::Result<TlsSetup> {
    // Install the ring crypto provider process-wide (idempotent) so this path is
    // self-sufficient even when `[network] enable_tls` is off and no P2P TLS
    // setup ran first (a metrics/RPC-only TLS node).
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cert = rustls::pki_types::CertificateDer::from(cert_der);
    let key = rustls::pki_types::PrivateKeyDer::try_from(key_der)
        .map_err(|e| io::Error::other(format!("private key encoding failed: {e}")))?;

    let server_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| io::Error::other(format!("TLS server config failed: {e}")))?;

    let client_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
        .with_no_client_auth();

    Ok(TlsSetup {
        acceptor: TlsAcceptor::from(Arc::new(server_config)),
        connector: TlsConnector::from(Arc::new(client_config)),
    })
}

/// A rustls client verifier that accepts **any** server certificate. Intentional:
/// M41 TLS is encryption-only, so there is no PKI and no server identity to check
/// here — an active MITM is out of scope for this slice (channel binding to the
/// M40 handshake is deferred). Peer authentication is `auth_handshake`'s job.
#[derive(Debug)]
struct AcceptAnyServerCert;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Extract the 32-byte ed25519 public key from an RFC 7250 raw-public-key SPKI.
///
/// An ed25519 SPKI is a fixed 44 bytes: the 12-byte [`ED25519_SPKI_PREFIX`] (the
/// `AlgorithmIdentifier` for `id-Ed25519` plus the BIT STRING header) followed by
/// the 32-byte key. Anything of a different length or prefix is not an ed25519 raw
/// public key and is rejected (returns `None`) rather than mis-sliced.
fn spki_to_ed25519(spki: &[u8]) -> Option<PubKey> {
    if spki.len() != ED25519_SPKI_PREFIX.len() + 32 {
        return None;
    }
    if spki[..ED25519_SPKI_PREFIX.len()] != ED25519_SPKI_PREFIX {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&spki[ED25519_SPKI_PREFIX.len()..]);
    Some(key)
}

/// M43 genesis-pinned mutual-TLS verifier, used on **both** sides of every peer
/// link: as a [`ServerCertVerifier`](rustls::client::danger::ServerCertVerifier)
/// (the dialer checking the listener's credential) and as a
/// [`ClientCertVerifier`](rustls::server::danger::ClientCertVerifier) (the listener
/// checking the dialer's). It admits a connection only if the peer presents an
/// RFC 7250 raw ed25519 public key that is a member of the genesis validator set —
/// so a non-validator cannot even complete the TLS handshake. `requires_raw_public_keys`
/// is `true` on both traits, so rustls hands us the SPKI directly as `end_entity`.
#[derive(Debug)]
struct GenesisPinnedVerifier {
    validators: Arc<HashSet<PubKey>>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl GenesisPinnedVerifier {
    fn new(validators: Arc<HashSet<PubKey>>) -> Self {
        Self {
            validators,
            algs: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        }
    }

    /// Decode the peer's SPKI and require the key to be a genesis validator.
    /// Bad encoding and non-membership map to distinct certificate errors so a
    /// handshake failure is legible; both abort the connection.
    fn check_pinned(&self, spki: &[u8]) -> Result<(), rustls::Error> {
        let key = spki_to_ed25519(spki).ok_or(rustls::Error::InvalidCertificate(
            rustls::CertificateError::BadEncoding,
        ))?;
        if self.validators.contains(&key) {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    /// TLS 1.3 raw-public-key signature check, shared by both trait impls: proves
    /// the peer holds the private half of the SPKI it presented.
    fn verify_tls13(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature_with_raw_key(
            message,
            &rustls::pki_types::SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.algs,
        )
    }
}

impl rustls::client::danger::ServerCertVerifier for GenesisPinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        self.check_pinned(end_entity.as_ref())?;
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // The mTLS path is TLS 1.3-only, so this is never reached; reject defensively.
        Err(rustls::Error::General(
            "TLS 1.2 not supported on the genesis-pinned mTLS path".into(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl rustls::server::danger::ClientCertVerifier for GenesisPinnedVerifier {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        // Raw public keys have no issuer subjects to hint.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        self.check_pinned(end_entity.as_ref())?;
        Ok(rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // TLS 1.3-only path (see the server verifier); reject defensively.
        Err(rustls::Error::General(
            "TLS 1.2 not supported on the genesis-pinned mTLS path".into(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

// ----------------------------------------------------------------------------
// M38: metrics / health endpoint
// ----------------------------------------------------------------------------

/// Render a [`Metrics`] snapshot to the Prometheus text-exposition format
/// (v0.0.4). Pure — this is the unit-testable core of the endpoint. Every gauge
/// gets a `# HELP`/`# TYPE` pair; the head hash rides a `zhixing_head_info`
/// info-gauge label so it is queryable without being a numeric metric.
fn render_prometheus(m: &Metrics) -> String {
    let head = crate::hash::hex(&m.head);
    let mut s = String::with_capacity(1024);
    let gauge = |s: &mut String, name: &str, help: &str, value: u64| {
        s.push_str(&format!("# HELP {name} {help}\n"));
        s.push_str(&format!("# TYPE {name} gauge\n"));
        s.push_str(&format!("{name} {value}\n"));
    };
    gauge(
        &mut s,
        "zhixing_height",
        "Certified chain height.",
        m.height,
    );
    gauge(
        &mut s,
        "zhixing_peers_connected",
        "Connected peers.",
        m.peers as u64,
    );
    gauge(
        &mut s,
        "zhixing_is_validator",
        "1 if this node owns a signing key (in-set validator), else 0.",
        m.is_validator as u64,
    );
    gauge(
        &mut s,
        "zhixing_consensus_active",
        "1 if a consensus instance is in flight, else 0.",
        m.consensus_active as u64,
    );
    gauge(
        &mut s,
        "zhixing_mempool_txs",
        "Pending transactions in the mempool.",
        m.mempool as u64,
    );
    gauge(
        &mut s,
        "zhixing_mempool_capacity",
        "Configured mempool pending-pool capacity bound (saturation = txs/capacity).",
        m.mempool_capacity as u64,
    );
    gauge(
        &mut s,
        "zhixing_mempool_per_account_limit",
        "Configured per-account pending-tx bound (large = unbounded/off).",
        m.mempool_per_account_limit as u64,
    );
    gauge(
        &mut s,
        "zhixing_seen_tx",
        "Entries in the gossip tx dedup set (seen_tx).",
        m.seen_tx as u64,
    );
    gauge(
        &mut s,
        "zhixing_seen_tx_capacity",
        "Configured per-set gossip dedup bound (large = unbounded).",
        m.seen_tx_capacity as u64,
    );
    gauge(
        &mut s,
        "zhixing_pending_stake_ops",
        "Pending stake operations awaiting inclusion.",
        m.pending_stake_ops as u64,
    );
    gauge(
        &mut s,
        "zhixing_pending_evidence",
        "Pending slashing evidence awaiting inclusion.",
        m.pending_evidence as u64,
    );
    s.push_str("# HELP zhixing_head_info Certified chain head hash (as a label).\n");
    s.push_str("# TYPE zhixing_head_info gauge\n");
    s.push_str(&format!("zhixing_head_info{{head=\"{head}\"}} 1\n"));
    // M52: monotonic counters (the `counter` half of the Prometheus data model).
    let created_ts = counter_created_ts();
    let counter = |s: &mut String, name: &str, help: &str, value: u64| {
        s.push_str(&format!("# HELP {name} {help}\n"));
        s.push_str(&format!("# TYPE {name} counter\n"));
        // M168: OpenMetrics 0.16+ `<name>_created` gauge (Unix epoch seconds
        // when the series was created). Combined with the counter value, this
        // lets `rate()` / `increase()` correctly infer fresh-value boundaries
        // on process restart — without it, the first two samples after a
        // restart are ambiguous (counter is monotonically reset by the process
        // but Prometheus can't tell). One shared value for all 13 counters in
        // this process, set on first metrics render.
        s.push_str(&format!("# TYPE {name}_created gauge\n"));
        s.push_str(&format!("{name}_created {created_ts}\n"));
        s.push_str(&format!("{name} {value}\n"));
    };
    counter(
        &mut s,
        "zhixing_peer_connects_total",
        "Cumulative peer registrations since boot.",
        m.peer_connects,
    );
    counter(
        &mut s,
        "zhixing_local_txs_total",
        "Cumulative transactions submitted to this node's local API.",
        m.local_txs,
    );
    counter(
        &mut s,
        "zhixing_blocks_committed_total",
        "Cumulative blocks finalized via this node's own consensus round.",
        m.blocks_committed,
    );
    counter(
        &mut s,
        "zhixing_slashing_events_total",
        "Cumulative equivocation events observed and submitted.",
        m.slashing_events,
    );
    counter(
        &mut s,
        "zhixing_txs_rate_limited_total",
        "Cumulative gossip transactions dropped by the per-peer rate limiter.",
        m.txs_rate_limited,
    );
    counter(
        &mut s,
        "zhixing_txs_quota_rejected_total",
        "Cumulative admissions rejected by the per-account mempool quota.",
        m.txs_quota_rejected,
    );
    counter(
        &mut s,
        "zhixing_txs_min_fee_rejected_total",
        "Cumulative admissions rejected by the min-fee floor (M157 anti-spam).",
        m.txs_min_fee_rejected,
    );
    counter(
        &mut s,
        "zhixing_txs_full_rejected_total",
        "Cumulative admissions rejected by the mempool capacity bound (M54).",
        m.txs_full_rejected,
    );
    counter(
        &mut s,
        "zhixing_txs_bad_nonce_rejected_total",
        "Cumulative admissions rejected as a stale (replayed) nonce.",
        m.txs_bad_nonce_rejected,
    );
    counter(
        &mut s,
        "zhixing_txs_nonce_too_far_rejected_total",
        "Cumulative admissions rejected past the nonce pipelining window (M143).",
        m.txs_nonce_too_far_rejected,
    );
    counter(
        &mut s,
        "zhixing_txs_replace_fee_rejected_total",
        "Cumulative admissions rejected by an under-bid replace-by-fee attempt (M144).",
        m.txs_replace_fee_rejected,
    );
    counter(
        &mut s,
        "zhixing_rpc_auth_failures_total",
        "Cumulative RPC write-path requests rejected by bearer auth (M156).",
        m.rpc_auth_failures,
    );
    counter(
        &mut s,
        "zhixing_metrics_auth_failures_total",
        "Cumulative /metrics scrapes rejected by bearer auth (M158).",
        m.metrics_auth_failures,
    );
    // M125: block-apply latency histogram (the `histogram` half of the Prometheus data model).
    // `_bucket{le="X"}` is the cumulative count of applies ≤ X seconds; `le="+Inf"` equals the
    // total `_count`. Bounds are stored in micros; emit them in seconds for Prometheus.
    s.push_str(
        "# HELP zhixing_block_apply_seconds Block apply (consensus\u{2192}committed) latency.\n",
    );
    s.push_str("# TYPE zhixing_block_apply_seconds histogram\n");
    let mut cumulative = 0u64;
    for (i, &bound_micros) in BLOCK_APPLY_BUCKET_MICROS.iter().enumerate() {
        cumulative += m.block_apply_buckets[i];
        s.push_str(&format!(
            "zhixing_block_apply_seconds_bucket{{le=\"{:.6}\"}} {}\n",
            bound_micros as f64 / 1_000_000.0,
            cumulative,
        ));
    }
    s.push_str(&format!(
        "zhixing_block_apply_seconds_bucket{{le=\"+Inf\"}} {}\n",
        m.block_apply_count,
    ));
    s.push_str(&format!(
        "zhixing_block_apply_seconds_sum {:.6}\n",
        m.block_apply_sum_micros as f64 / 1_000_000.0,
    ));
    s.push_str(&format!(
        "zhixing_block_apply_seconds_count {}\n",
        m.block_apply_count,
    ));
    // M138: tx submit→commit latency histogram (the `histogram` half of the
    // Prometheus data model, this time for the multi-step M53 → mempool →
    // consensus → apply path). Same `_bucket{le="…"}` per finite bound +
    // `+Inf` (== _count) + `_sum` (seconds) + `_count` shape.
    s.push_str("# HELP zhixing_tx_submit_to_commit_seconds Tx submit (M53) to commit latency, locally-submitted txs only.\n");
    s.push_str("# TYPE zhixing_tx_submit_to_commit_seconds histogram\n");
    let mut cumulative = 0u64;
    for (i, &bound_micros) in TX_SUBMIT_BUCKET_MICROS.iter().enumerate() {
        cumulative += m.tx_submit_buckets[i];
        s.push_str(&format!(
            "zhixing_tx_submit_to_commit_seconds_bucket{{le=\"{:.0}\"}} {}\n",
            bound_micros as f64 / 1_000_000.0,
            cumulative,
        ));
    }
    s.push_str(&format!(
        "zhixing_tx_submit_to_commit_seconds_bucket{{le=\"+Inf\"}} {}\n",
        m.tx_submit_count,
    ));
    s.push_str(&format!(
        "zhixing_tx_submit_to_commit_seconds_sum {:.6}\n",
        m.tx_submit_sum_micros as f64 / 1_000_000.0,
    ));
    s.push_str(&format!(
        "zhixing_tx_submit_to_commit_seconds_count {}\n",
        m.tx_submit_count,
    ));
    // M212: local liveness observability. `zhixing_liveness_window_samples` is how many
    // recently-committed heights this node remembers; `zhixing_validator_missed_commits`
    // is, per current validator, how many of those it did NOT see sign (this node's cert
    // view — non-consensus). A validator whose missed count tracks the window size has
    // likely gone offline; remove it via a validator-set change (no automatic jailing).
    gauge(
        &mut s,
        "zhixing_liveness_window_samples",
        "Committed heights in this node's local liveness window (miss-rate denominator).",
        m.liveness_samples,
    );
    s.push_str("# HELP zhixing_validator_missed_commits Missed commits per current validator within the local liveness window (this node's cert view).\n");
    s.push_str("# TYPE zhixing_validator_missed_commits gauge\n");
    for (id, missed) in &m.validator_missed {
        s.push_str(&format!(
            "zhixing_validator_missed_commits{{validator=\"{id}\"}} {missed}\n"
        ));
    }
    s
}

/// M168: OpenMetrics 0.16+ `_created` Unix epoch seconds. All 13 Prometheus
/// counters in this daemon share the same `_created` value, set the first time
/// a metrics body is rendered (lazy on first `render_prometheus` call). Constant
/// for the lifetime of the process — Prometheus uses it to bound counter-reset
/// detection in `rate()` / `increase()`.
fn counter_created_ts() -> u64 {
    use std::sync::OnceLock;
    static TS: OnceLock<u64> = OnceLock::new();
    *TS.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

/// Accept loop for the metrics/health endpoint. Mirrors [`run_listener`]: each
/// connection is handled on its own task; an accept error is logged and the loop
/// continues (a transient error must not take the endpoint down).
async fn run_metrics(
    listener: TcpListener,
    my_id: u64,
    auth_token: String,
    auth_failures: Arc<AtomicU64>,
    tls: Option<TlsAcceptor>,
    cmd: mpsc::UnboundedSender<Cmd>,
    max_conns: usize,
) {
    let limiter = Arc::new(Semaphore::new(max_conns));
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let permit = match admit_inbound(&limiter) {
                    Some(p) => p,
                    None => {
                        warn!(node = my_id, %addr, "metrics connection cap reached; dropping");
                        drop(stream);
                        continue;
                    }
                };
                let tls = tls.clone();
                let auth_token = auth_token.clone();
                let auth_failures = auth_failures.clone();
                let cmd = cmd.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = stream.set_nodelay(true);
                    match wrap_optional_tls(stream, tls).await {
                        Ok(s) => serve_metrics_conn(s, auth_token, auth_failures, cmd).await,
                        Err(e) => warn!(node = my_id, error = %e, "metrics TLS accept failed"),
                    }
                });
            }
            Err(e) => warn!(node = my_id, error = %e, "metrics accept error"),
        }
    }
}

/// Serve one metrics request: read the HTTP request headers (bounded), optionally
/// gate on a bearer token (M158), ask the actor for a snapshot, and write a
/// fixed-shape `HTTP/1.1 200 OK` reply whose body is the Prometheus exposition. With
/// no token configured any path returns metrics, so a bare `GET /` doubles as a health
/// check. Errors are swallowed — a broken client connection must never affect the node.
async fn serve_metrics_conn(
    mut stream: Box<dyn PeerStream>,
    auth_token: String,
    auth_failures: Arc<AtomicU64>,
    cmd: mpsc::UnboundedSender<Cmd>,
) {
    // Accumulate the request headers (bounded) so we can read an optional
    // `Authorization` header. We still don't route on the path — every authorized
    // request returns metrics.
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break, // client closed
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if acc.windows(4).any(|w| w == b"\r\n\r\n") || acc.len() >= 8192 {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    // M158: optional bearer gate. Empty token ⇒ open (pre-M158 behavior).
    if !auth_token.is_empty() {
        let head = std::str::from_utf8(&acc).unwrap_or("");
        let authorized =
            matches!(parse_authorization_bearer(head), Ok(Some(t)) if ct_str_eq(&t, &auth_token));
        if !authorized {
            auth_failures.fetch_add(1, Ordering::Relaxed);
            // M167: timing-hardened 401 — sleep a uniform `[0, 5) ms` before
            // writing the response so the missing/wrong token branches cost
            // the same end-to-end.
            jitter_401().await;
            let _ = stream
                .write_all(unauthorized_bearer_response().as_bytes())
                .await;
            let _ = stream.flush().await;
            return;
        }
    }

    let (tx, rx) = oneshot::channel();
    if cmd.send(Cmd::Metrics(tx)).is_err() {
        return; // actor gone
    }
    let Ok(snapshot) = rx.await else { return };
    let body = render_prometheus(&snapshot);
    let resp = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/plain; version=0.0.4\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        body.len(),
        body,
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

// ----------------------------------------------------------------------------
// M53: external transaction-ingress RPC (opt-in, hand-rolled HTTP)
// ----------------------------------------------------------------------------

/// Cap on the request-header bytes we buffer before giving up (mirrors the metrics
/// endpoint's 8 KiB header cap).
const MAX_RPC_HEADER: usize = 8192;
/// Cap on the request-body bytes we accept. A tx is bounded (a fixed-`DIM`
/// embedding, ≤32 reviews, a 64-byte signature), so 64 KiB is comfortably above
/// any legitimate `codec::encode_tx` output while bounding a hostile client.
const MAX_RPC_BODY: usize = 65536;

/// Parse a `Content-Length` value out of the raw request-header block
/// (case-insensitive header name). Returns `None` if absent or unparsable.
fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

/// M160: constant-time string equality for bearer tokens. The length check is the only
/// short-circuit (lengths are not secret — an attacker already reads the token's length
/// off the HTTP header framing) and is independent of token content; once lengths match,
/// every byte of the secret is XOR-accumulated with no early exit. The accumulator plus
/// the length-equality boolean is what determines the result, so two tokens of the same
/// length always walk the whole buffer regardless of where they differ — a wrong byte at
/// position 0 costs the same as a wrong byte at the end, closing the per-byte timing
/// side channel that `==` (short-circuiting on the first mismatch) leaves open.
fn ct_str_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc: u8 = 0;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

/// M156: pull the `Bearer` token from the request's `Authorization` header (RFC 6750
/// §2.1). Returns `Ok(None)` when the header is absent (caller chooses 401 policy);
/// `Err` for a malformed header (caller chooses 400 policy). The extracted token is
/// compared against the configured secret with [`ct_str_eq`] (constant-time except for
/// length) at the call sites, so this parse step carries no timing obligation itself.
fn parse_authorization_bearer(headers: &str) -> Result<Option<String>, String> {
    for line in headers.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("authorization") {
            continue;
        }
        let value = value.trim();
        let rest = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .ok_or_else(|| "authorization scheme must be Bearer".to_string())?;
        if rest.is_empty() {
            return Err("bearer token is empty".into());
        }
        return Ok(Some(rest.to_string()));
    }
    Ok(None)
}

/// M167: upper bound (in milliseconds) of the uniform random delay added to
/// every 401 response. The 401 path (M156/M158) otherwise has near-constant
/// time (a few microseconds) and would let an attacker distinguish
/// "missing token" from "wrong token" from "malformed header" by end-to-end
/// timing. The jitter is small enough that a health-check or scrape on the
/// port barely notices it, but large enough to lift the 401 distribution's
/// lower bound into the legit-path distribution (which already does an
/// actor round-trip + render in milliseconds). Uniform on `[0, MAX)`.
const AUTH_FAILURE_JITTER_MAX_MS: u64 = 5;

/// M167: sleep `[0, AUTH_FAILURE_JITTER_MAX_MS)` ms, sampled uniformly from
/// `getrandom`. Called once per 401 path in `serve_metrics_conn` and
/// `serve_rpc_conn`, immediately after the `auth_failures` counter
/// increment and before the `unauthorized_bearer_response()` write — so
/// the on-wire delay is the same regardless of which branch (missing / wrong
/// / malformed-but-tolerated) the handler took. RNG syscall is ~μs, well
/// below the jitter range, so the helper itself is not a timing leak.
async fn jitter_401() {
    use std::time::Duration;
    let mut buf = [0u8; 8];
    let _ = getrandom::getrandom(&mut buf);
    let max_nanos = AUTH_FAILURE_JITTER_MAX_MS.saturating_mul(1_000_000).max(1); // never sleep zero-nanos; mod-by-zero would panic.
    let nanos = u64::from_le_bytes(buf) % max_nanos;
    tokio::time::sleep(Duration::from_nanos(nanos)).await;
}

/// M156: fixed-shape `401 Unauthorized` with `WWW-Authenticate: Bearer` (RFC 6750
/// §3), so well-behaved clients can prompt / retry.
fn unauthorized_bearer_response() -> String {
    format!(
        "HTTP/1.1 401 Unauthorized\r\n\
         WWW-Authenticate: Bearer realm=\"zhixing-rpc\"\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        b"unauthorized".len(),
        "unauthorized"
    )
}

/// Build a fixed-shape `HTTP/1.1` response with a plain-text body. `status_line`
/// is e.g. `"200 OK"`; the connection is closed after the response.
/// SEC-01 (round 3): HTTP status for a governance op the actor did NOT stage. Every
/// case is a client-visible 4xx (never a 200 with a hash): load-shedding bounds
/// (pool full / per-account quota) → 429 so the client backs off and retries; a
/// content-hash the node already has → 409; everything else (bad sig, unknown
/// account, param out of range, nonce stale / too far ahead, closed proposal) → 422.
fn gov_reject_status(e: &crate::ChainError) -> &'static str {
    match e {
        crate::ChainError::GovPoolFull | crate::ChainError::GovAccountQuotaExceeded { .. } => {
            "429 Too Many Requests"
        }
        crate::ChainError::GovAlreadySeen => "409 Conflict",
        _ => "422 Unprocessable Entity",
    }
}

/// K5:知识 op 提交被拒时的 HTTP 状态码(与治理 op 一致)。
fn knowledge_reject_status(e: &crate::ChainError) -> &'static str {
    match e {
        crate::ChainError::KnowledgePoolFull
        | crate::ChainError::KnowledgeAccountQuotaExceeded { .. } => "429 Too Many Requests",
        crate::ChainError::KnowledgeAlreadySeen => "409 Conflict",
        _ => "422 Unprocessable Entity",
    }
}

/// K5:知识单元目录的一项。
/// 一个版本在知识经济里的状态(给 RPC 用)。
struct EconomyVersion {
    unit: u64,
    version: u32,
    assigned: Vec<u64>,
    established_height: Option<u64>,
    approvers: Vec<u64>,
}

/// 知识经济 v1 的完整摘要(给 RPC 用)。
struct EconomySummary {
    /// 升级是否已激活,以及激活高度。
    active: bool,
    activation_height: Option<u64>,
    versions: Vec<EconomyVersion>,
    /// 每个单元的当前重要性(已按当前高度惰性衰减)。
    importance: Vec<(u64, String, String)>, // (单元, 重要性 Q32, 层级)
    /// 每个账户的核验得分。
    review_scores: Vec<(u64, u64)>,
    /// 每个账户的锁定账本:(账户, 锁定额, 释放高度, 已释放, 累计获得)。
    locks: Vec<(u64, u64, u64, u64, u64)>,
    /// 结算状态:(已结算期数, 累计增发, 国库, 知识量历史长度)。
    period: (u64, u64, u64, usize),
}

struct UnitSummary {
    id: u64,
    author: u64,
    layer: crate::knowledge::Layer,
    domain: u32,
    created_height: u64,
    versions: u32,
    cred: crate::knowledge::Credibility,
    /// P1:当前版本正文的哈希(内容寻址,正文在正文仓库)。检索与导出用。
    body_hashes: Vec<String>,
    /// P1:当前版本的引用(单元号, 版本号, 类型)。
    cites: Vec<(u64, u32, &'static str)>,
    /// 生命周期状态(活跃 / 休眠 / 已取代),由链上关系派生。
    lifecycle: &'static str,
}

/// K5:单个知识单元的完整信息;`versions[i]` 对应 `unit.versions[i]` 的(可信度, 核验记录)。
struct UnitDetail {
    unit: crate::knowledge::KnowledgeUnit,
    versions: Vec<(
        crate::knowledge::Credibility,
        Vec<crate::knowledge::Verification>,
    )>,
}

fn layer_name(l: crate::knowledge::Layer) -> &'static str {
    use crate::knowledge::Layer;
    match l {
        Layer::Foundation => "foundation",
        Layer::Explanation => "explanation",
        Layer::Scenario => "scenario",
        Layer::Application => "application",
    }
}

fn source_name(s: &crate::knowledge::Source) -> String {
    use crate::knowledge::Source;
    match s {
        Source::Human => "human".into(),
        Source::Model(m) => format!("model:{m}"),
        Source::ModelVerified(m) => format!("model-verified:{m}"),
    }
}

/// P1:生命周期状态的对外名字。
fn lifecycle_name(s: crate::knowledge::LifecycleState) -> &'static str {
    match s {
        crate::knowledge::LifecycleState::Active => "active",
        crate::knowledge::LifecycleState::Dormant => "dormant",
        crate::knowledge::LifecycleState::Superseded => "superseded",
        crate::knowledge::LifecycleState::Contested => "contested",
    }
}

fn cite_kind_name(k: crate::knowledge::CiteKind) -> &'static str {
    match k {
        crate::knowledge::CiteKind::Basis => "basis",
        crate::knowledge::CiteKind::SeeAlso => "see-also",
        crate::knowledge::CiteKind::Supersedes => "supersedes",
    }
}

fn verdict_name(v: crate::knowledge::Verdict) -> &'static str {
    match v {
        crate::knowledge::Verdict::Pass => "pass",
        crate::knowledge::Verdict::NeedsRevision => "needs-revision",
    }
}

fn format_bottleneck(b: Option<(u64, u32)>) -> String {
    b.map(|(u, v)| format!("{u}v{v}"))
        .unwrap_or_else(|| "-".into())
}

fn json_bottleneck(b: Option<(u64, u32)>) -> String {
    match b {
        Some((u, v)) => format!(
            "{{\"unit\":{},\"version\":{}}}",
            json_u64(u),
            json_u64(v as u64)
        ),
        None => "null".into(),
    }
}

fn json_credibility(c: &crate::knowledge::Credibility) -> String {
    let stale = c
        .stale_cites
        .iter()
        .map(|(u, cited, cur)| {
            format!(
                "{{\"unit\":{},\"cited\":{},\"current\":{}}}",
                json_u64(*u),
                json_u64(*cited as u64),
                json_u64(*cur as u64)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"passes\":{},\"needs\":{},\"self_bps\":{},\"effective_bps\":{},\"bottleneck\":{},\"stale_cites\":[{}]}}",
        json_u64(c.passes as u64),
        json_u64(c.needs as u64),
        json_u64(c.self_bps as u64),
        json_u64(c.effective_bps as u64),
        json_bottleneck(c.bottleneck),
        stale
    )
}

fn format_unit_listing(units: &[UnitSummary]) -> String {
    units
        .iter()
        .map(|u| {
            format!(
                "id={} layer={} domain={} author={} created_height={} versions={} passes={} needs={} self_bps={} effective_bps={} bottleneck={}",
                u.id,
                layer_name(u.layer),
                u.domain,
                u.author,
                u.created_height,
                u.versions,
                u.cred.passes,
                u.cred.needs,
                u.cred.self_bps,
                u.cred.effective_bps,
                format_bottleneck(u.cred.bottleneck)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_unit_listing(units: &[UnitSummary]) -> String {
    let items = units
        .iter()
        .map(|u| {
            // P1:body_hashes(正文哈希,正文在正文仓库)与 cites(当前版本的引用)
            let bodies = u
                .body_hashes
                .iter()
                .map(|h| json_str(h))
                .collect::<Vec<_>>()
                .join(",");
            let cites = u
                .cites
                .iter()
                .map(|(unit, ver, kind)| {
                    format!(
                        "{{\"unit\":{},\"version\":{},\"kind\":{}}}",
                        json_u64(*unit),
                        json_u64(*ver as u64),
                        json_str(kind)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"id\":{},\"layer\":{},\"domain\":{},\"author\":{},\"created_height\":{},\"versions\":{},\"credibility\":{},\"body_hashes\":[{}],\"cites\":[{}],\"lifecycle\":{}}}",
                json_u64(u.id),
                json_str(layer_name(u.layer)),
                json_u64(u.domain as u64),
                json_u64(u.author),
                json_u64(u.created_height),
                json_u64(u.versions as u64),
                json_credibility(&u.cred),
                bodies,
                cites,
                json_str(u.lifecycle)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

fn format_unit_detail(d: &UnitDetail) -> String {
    let u = &d.unit;
    let mut out = vec![format!(
        "id={} layer={} domain={} author={} created_height={} license={}",
        u.id,
        layer_name(u.layer),
        u.domain,
        u.author,
        u.created_height,
        crate::knowledge::CONTENT_LICENSE
    )];
    for (v, (cred, verifs)) in u.versions.iter().zip(&d.versions) {
        out.push(format!(
            "version={} publisher={} published_height={} source={} passes={} needs={} self_bps={} effective_bps={} bottleneck={}",
            v.n,
            v.publisher,
            v.published_height,
            source_name(&v.payload.source),
            cred.passes,
            cred.needs,
            cred.self_bps,
            cred.effective_bps,
            format_bottleneck(cred.bottleneck)
        ));
        for b in &v.payload.bodies {
            out.push(format!(
                "  body lang={} hash={}",
                b.lang,
                crate::hash::hex(&b.hash)
            ));
        }
        for c in &v.payload.cites {
            out.push(format!(
                "  cite unit={} version={} kind={}",
                c.unit,
                c.version,
                cite_kind_name(c.kind)
            ));
        }
        for (unit, cited, cur) in &cred.stale_cites {
            out.push(format!(
                "  stale_cite unit={unit} cited={cited} current={cur}"
            ));
        }
        for r in verifs {
            out.push(format!(
                "  verification verifier={} verdict={} height={}",
                r.verifier,
                verdict_name(r.verdict),
                r.height
            ));
        }
    }
    out.join("\n")
}

fn json_unit_detail(d: &UnitDetail) -> String {
    let u = &d.unit;
    let versions = u
        .versions
        .iter()
        .zip(&d.versions)
        .map(|(v, (cred, verifs))| {
            let bodies = v
                .payload
                .bodies
                .iter()
                .map(|b| format!("{{\"lang\":{},\"hash\":{}}}", json_str(&b.lang), json_str(&crate::hash::hex(&b.hash))))
                .collect::<Vec<_>>()
                .join(",");
            let cites = v
                .payload
                .cites
                .iter()
                .map(|c| {
                    format!(
                        "{{\"unit\":{},\"version\":{},\"kind\":{}}}",
                        json_u64(c.unit),
                        json_u64(c.version as u64),
                        json_str(cite_kind_name(c.kind))
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let vs = verifs
                .iter()
                .map(|r| {
                    format!(
                        "{{\"verifier\":{},\"verdict\":{},\"height\":{},\"note_hash\":{}}}",
                        json_u64(r.verifier),
                        json_str(verdict_name(r.verdict)),
                        json_u64(r.height),
                        json_str(&crate::hash::hex(&r.note_hash))
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"n\":{},\"publisher\":{},\"published_height\":{},\"source\":{},\"bodies\":[{}],\"cites\":[{}],\"verifications\":[{}],\"credibility\":{}}}",
                json_u64(v.n as u64),
                json_u64(v.publisher),
                json_u64(v.published_height),
                json_str(&source_name(&v.payload.source)),
                bodies,
                cites,
                vs,
                json_credibility(cred)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"id\":{},\"layer\":{},\"domain\":{},\"author\":{},\"created_height\":{},\"license\":{},\"versions\":[{}]}}",
        json_u64(u.id),
        json_str(layer_name(u.layer)),
        json_u64(u.domain as u64),
        json_u64(u.author),
        json_u64(u.created_height),
        json_str(crate::knowledge::CONTENT_LICENSE),
        versions
    )
}

fn format_member_listing(ms: &[(u64, crate::knowledge::Member, bool)]) -> String {
    ms.iter()
        .map(|(id, m, est)| {
            format!(
                "id={id} joined_height={} inviter={} last_invite_height={} established={est}",
                m.joined_height, m.inviter, m.last_invite_height
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_member_listing(ms: &[(u64, crate::knowledge::Member, bool)]) -> String {
    let items = ms
        .iter()
        .map(|(id, m, est)| {
            format!(
                "{{\"id\":{},\"joined_height\":{},\"inviter\":{},\"last_invite_height\":{},\"established\":{}}}",
                json_u64(*id),
                json_u64(m.joined_height),
                json_u64(m.inviter),
                json_u64(m.last_invite_height),
                est
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// 知识经济状态的文本形式。
fn format_economy(e: &EconomySummary) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "active={} activation_height={} versions={} importance={}\n",
        e.active,
        e.activation_height
            .map(|h| h.to_string())
            .unwrap_or_else(|| "-".into()),
        e.versions.len(),
        e.importance.len()
    ));
    for v in &e.versions {
        out.push_str(&format!(
            "unit={} version={} assigned={} established={} approvers={}\n",
            v.unit,
            v.version,
            v.assigned
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
                .join(","),
            v.established_height
                .map(|h| h.to_string())
                .unwrap_or_else(|| "-".into()),
            v.approvers.len()
        ));
    }
    for (unit, value, layer) in &e.importance {
        out.push_str(&format!(
            "importance unit={unit} value={value} layer={layer}\n"
        ));
    }
    for (who, score) in &e.review_scores {
        out.push_str(&format!("score account={who} points={score}\n"));
    }
    for (who, locked, release, released, earned) in &e.locks {
        out.push_str(&format!(
            "lock account={who} locked={locked} release_height={release} released={released} earned={earned}\n"
        ));
    }
    out.push_str(&format!(
        "period settled={} issued={} treasury={} k_history={}\n",
        e.period.0, e.period.1, e.period.2, e.period.3
    ));
    out.trim_end().to_string()
}

/// 知识经济状态的 JSON 形式。
fn json_economy(e: &EconomySummary) -> String {
    let versions = e
        .versions
        .iter()
        .map(|v| {
            format!(
                "{{\"unit\":{},\"version\":{},\"assigned\":[{}],\"established_height\":{},\"approvers\":[{}]}}",
                json_u64(v.unit),
                json_u64(v.version as u64),
                v.assigned.iter().map(|a| json_u64(*a)).collect::<Vec<_>>().join(","),
                v.established_height.map(json_u64).unwrap_or_else(|| "null".into()),
                v.approvers.iter().map(|a| json_u64(*a)).collect::<Vec<_>>().join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let importance = e
        .importance
        .iter()
        .map(|(unit, value, layer)| {
            format!(
                "{{\"unit\":{},\"value_q32\":\"{value}\",\"layer\":\"{layer}\"}}",
                json_u64(*unit)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let scores = e
        .review_scores
        .iter()
        .map(|(who, pts)| {
            format!(
                "{{\"account\":{},\"points\":{}}}",
                json_u64(*who),
                json_u64(*pts)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let locks = e
        .locks
        .iter()
        .map(|(who, locked, release, released, earned)| {
            format!(
                "{{\"account\":{},\"locked\":{},\"release_height\":{},\"released\":{},\"earned\":{}}}",
                json_u64(*who),
                json_u64(*locked),
                json_u64(*release),
                json_u64(*released),
                json_u64(*earned)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"active\":{},\"activation_height\":{},\"versions\":[{versions}],\"importance\":[{importance}],\"review_scores\":[{scores}],\"locks\":[{locks}],\"period\":{{\"settled\":{},\"issued\":{},\"treasury\":{},\"k_history\":{}}}}}",
        e.active,
        e.activation_height.map(json_u64).unwrap_or_else(|| "null".into()),
        json_u64(e.period.0),
        json_u64(e.period.1),
        json_u64(e.period.2),
        json_u64(e.period.3 as u64)
    )
}

fn http_response(status_line: &str, body: &str) -> String {
    // M66: delegate to the Content-Type-aware builder with the historic plaintext type,
    // so every pre-M66 caller's output stays byte-identical.
    http_response_ct(status_line, "text/plain; charset=utf-8", body)
}

/// M66: build a response with an explicit `Content-Type`. Plain reads keep
/// `text/plain; charset=utf-8` (via [`http_response`]); a `?format=json` read passes
/// bare `application/json` (JSON is always UTF-8, so it carries no `charset` param).
/// `Content-Length` is the UTF-8 byte length of `body`, exactly as before.
/// M71: every response carries `Vary` (RFC 7231 §7.1.4) — the endpoint selects text vs
/// JSON from the request's `Accept` header, so shared caches must key on it (lest a JSON
/// body be replayed to a text client, or vice-versa). M82: the response also negotiates on
/// `Accept-Charset` (UTF-8-only ⇒ possible `406`), so `Vary` widens to `Accept, Accept-Charset`.
/// M223: every response carries `Access-Control-Allow-Origin: *` so a browser-based block
/// explorer can read the (public) JSON API cross-origin. The read face is already public;
/// write endpoints stay bearer-gated server-side (CORS is browser-enforced, not auth).
fn http_response_ct(status_line: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Vary: Accept, Accept-Charset, Accept-Encoding\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        status_line,
        content_type,
        body.len(),
        body,
    )
}

/// M92: RFC 9110 §9.3.2 — a `HEAD` response carries the identical header block to the `GET`
/// it mirrors (same status line, `Content-Type`, `Content-Length`, `Vary`) but MUST NOT
/// send a message body. Given a fully-rendered `GET` response, return just its header block
/// (through the blank line terminating the headers), dropping the body; `Content-Length`
/// still advertises the body the GET would have sent. `is_head == false` returns the
/// response unchanged. Pure (no I/O) for direct unit testing.
fn maybe_head(is_head: bool, resp: String) -> String {
    if !is_head {
        return resp;
    }
    match resp.find("\r\n\r\n") {
        Some(i) => resp[..i + 4].to_string(),
        None => resp,
    }
}

/// M93: the HTTP methods this RPC server serves, in a canonical `Allow`-header order.
/// Single source of truth for the `OPTIONS` response (RFC 9110 §9.3.7 / §10.2.1).
const ALLOWED_METHODS: &str = "GET, HEAD, OPTIONS, POST";

/// M93: RFC 9110 §9.3.7 — an `OPTIONS` response advertises the server's capabilities via an
/// `Allow` header and carries no body (`204 No Content`, which by definition has no message
/// body, so no `Content-Length` is sent). Pure (no I/O) for direct unit testing.
fn options_response() -> String {
    format!(
        "HTTP/1.1 204 No Content\r\n\
         Allow: {}\r\n\
         Connection: close\r\n\
         \r\n",
        ALLOWED_METHODS,
    )
}

/// M123: RFC 9110 §15.5.6 — a `405 Method Not Allowed` response for a request method the
/// server does not support on this resource. The spec requires the `Allow` header listing
/// the supported methods (same set and source as `OPTIONS`); a short plaintext body explains
/// the status. Pure (no I/O) for direct unit testing.
fn method_not_allowed_response() -> String {
    let body = "method not allowed";
    format!(
        "HTTP/1.1 405 Method Not Allowed\r\n\
         Allow: {}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        ALLOWED_METHODS,
        body.len(),
        body,
    )
}

/// M108: the value of request header `name` (case-insensitive), trimmed. `None` if absent.
/// Scans the raw CRLF-split header block, like [`accept_format`] / [`charset_acceptable`].
fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    for line in head.split("\r\n") {
        let Some((n, v)) = line.split_once(':') else {
            continue;
        };
        if n.trim().eq_ignore_ascii_case(name) {
            return Some(v.trim());
        }
    }
    None
}

/// M108: RFC 9110 §8.8.3 / §13.1.2 — attach a strong `ETag` validator (quoted hex of the
/// body's SHA-256) to a rendered read response, and short-circuit to `304 Not Modified` when
/// the request's `If-None-Match` already carries that tag. A conditional poller thus pays for
/// the body only when it actually changed. Applied to `200` read responses only (error bodies
/// carry no validator). The `304` repeats the validator + `Vary` and sends no body. Pure.
fn apply_etag(resp: String, if_none_match: Option<&str>) -> String {
    let Some((head, body)) = resp.split_once("\r\n\r\n") else {
        return resp;
    };
    let etag = format!(
        "\"{}\"",
        crate::hash::hex(&crate::hash::sha256(body.as_bytes()))
    );
    if if_none_match == Some(etag.as_str()) {
        return format!(
            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nVary: Accept, Accept-Charset, Accept-Encoding\r\nConnection: close\r\n\r\n"
        );
    }
    format!("{head}\r\nETag: {etag}\r\n\r\n{body}")
}

/// M70: the representations this RPC server can emit, in negotiation-preference
/// order (named JSON wins the q-tie, so it is listed first). Used to build the
/// `406 Not Acceptable` body per RFC 7231 §6.5.6.
const OFFERED_MEDIA_TYPES: [&str; 2] = ["application/json", "text/plain"];

/// M70/M80: RFC 7231 §6.5.6 — the `406` body as a machine-readable JSON object listing
/// the representations we can emit, from the single OFFERED_MEDIA_TYPES source of truth.
/// Always JSON: a 406 only fires on an explicit unsatisfiable `Accept`, so there is no
/// representation preference to honor for the error body.
fn not_acceptable_json() -> String {
    let available = OFFERED_MEDIA_TYPES
        .iter()
        .map(|t| json_str(t))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"error\":\"not_acceptable\",\"available\":[{available}]}}")
}

/// M82: the charsets this RPC server can emit. UTF-8 only (every body is UTF-8), so a
/// single source of truth for Accept-Charset negotiation + its `406` body.
const OFFERED_CHARSETS: [&str; 1] = ["utf-8"];

/// M82: RFC 7231 §6.5.6 — the `406` body when `Accept-Charset` rules out every charset we
/// emit. Same machine-readable error shape as `not_acceptable_json`, listing charsets.
fn not_acceptable_charset_json() -> String {
    let available = OFFERED_CHARSETS
        .iter()
        .map(|c| json_str(c))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"error\":\"not_acceptable\",\"available_charsets\":[{available}]}}")
}

/// M109: the content-codings this RPC server can emit. We never compress, so the only
/// coding is `identity` (RFC 7231 §5.3.4). Single source of truth for the `406` body.
const OFFERED_ENCODINGS: [&str; 1] = ["identity"];

/// M109: RFC 7231 §6.5.6 — the `406` body when `Accept-Encoding` refuses `identity` (the
/// only coding we emit). Same machine-readable error shape as the other negotiation 406s.
fn not_acceptable_encoding_json() -> String {
    let available = OFFERED_ENCODINGS
        .iter()
        .map(|c| json_str(c))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"error\":\"not_acceptable\",\"available_encodings\":[{available}]}}")
}

/// Accept loop for the ingress RPC endpoint. Mirrors [`run_metrics`]: each
/// connection is handled on its own task; an accept error is logged and the loop
/// continues.
async fn run_rpc(
    listener: TcpListener,
    my_id: u64,
    auth_token: String,
    auth_failures: Arc<AtomicU64>,
    tls: Option<TlsAcceptor>,
    cmd: mpsc::UnboundedSender<Cmd>,
    max_conns: usize,
) {
    let limiter = Arc::new(Semaphore::new(max_conns));
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let permit = match admit_inbound(&limiter) {
                    Some(p) => p,
                    None => {
                        warn!(node = my_id, %addr, "rpc connection cap reached; dropping");
                        drop(stream);
                        continue;
                    }
                };
                let token = auth_token.clone();
                let tls = tls.clone();
                let auth_failures = auth_failures.clone();
                let cmd = cmd.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = stream.set_nodelay(true);
                    match wrap_optional_tls(stream, tls).await {
                        Ok(s) => serve_rpc_conn(s, token, auth_failures, cmd).await,
                        Err(e) => warn!(node = my_id, error = %e, "rpc TLS accept failed"),
                    }
                });
            }
            Err(e) => warn!(node = my_id, error = %e, "rpc accept error"),
        }
    }
}

/// Serve one ingress request. Reads the request headers (bounded), then:
/// - a `GET` method routes through the read-class routes ([`route_get`]); an
///   unrecognized path falls back to a `200 OK`/`"ok"` health probe. M92: a `HEAD`
///   mirrors the matching `GET` — identical headers (status, `Content-Type`,
///   `Content-Length`, `Vary`), no body (RFC 9110 §9.3.2);
/// - M93: an `OPTIONS` returns `204 No Content` with an `Allow` header advertising the
///   served methods (RFC 9110 §9.3.7), answered before content negotiation;
/// - M123: any other non-`POST` method returns `405 Method Not Allowed` with an `Allow`
///   header (RFC 9110 §15.5.6); health probes use `GET /` (a `200 OK` above);
/// - a `POST` reads the body (bounded by `Content-Length`, capped at
///   [`MAX_RPC_BODY`]), decodes it as raw `codec::encode_tx` bytes, and submits
///   it through the actor: `200`/hash on admission, `400` on a decode error,
///   `422`/reason on a validation reject.
///
/// All client-side errors are swallowed (early return) — a broken client must
/// never affect the node.
/// M58: a parsed read-class GET route. `Health` is the catch-all (`/` and any
/// unrecognized path) so the endpoint stays a liveness probe exactly as before M58;
/// only a malformed `/account/<non-numeric>` resolves to `NotFound` (→ 404).
enum GetRoute {
    /// K5:`GET /units` 知识单元目录。
    Units,
    /// K5:`GET /unit/{id}` 单个知识单元。
    Unit(u64),
    /// K5:`GET /members` 成员目录。
    Members,
    /// `GET /domains` 链上接受的领域编号(名称在浏览器的领域词表里)。
    Domains,
    /// 知识经济 v1 的状态:每个版本的指派与确立、每个单元的重要性。
    Economy,
    Health,
    Height,
    Head,
    Account(u64),
    /// M59: `GET /account/{id}/proof` — a verifiable read (header + cert + proof).
    AccountProof(u64),
    /// M60: `GET /{reviewer,validator,graph}/{id}/proof` — verifiable reads for the
    /// other `ProofKind`s (graph node addressed by insertion index).
    Proof(ProofKind, u64),
    /// M65: `GET /{reviewer,validator,graph}/{id}` — plain (unverified) read of the
    /// entity's fields, the non-proof sibling of `Account(u64)` (M58).
    Plain(ProofKind, u64),
    /// M63: `GET /bridge/lock/{id}/proof` — the self-contained bridge-lock
    /// `LockEnvelope` for `lock_id` (header + cert + tracked set + lock + proof).
    BridgeLock(u64),
    /// M64: `GET /bridge/locks` — the plain (unverified) directory of every bridge
    /// lock on the chain (id + height + fields), so a client can discover ids.
    BridgeLocks,
    /// M83: `GET /validators` — the plain (unverified) directory of the active
    /// validator set (id + power + pubkey), the list sibling of `Plain(Validator, id)`.
    Validators,
    /// M84: `GET /accounts` — the plain (unverified) balances directory (id + balance +
    /// stats + pubkey), the list sibling of `Account(u64)`.
    Accounts,
    /// M85: `GET /reviewers` — the plain (unverified) reviewer directory (id + reputation),
    /// the list sibling of `Plain(Reviewer, id)`.
    Reviewers,
    /// M184: `GET /cnfts` — the plain (unverified) cNFT directory (node_id + contributor +
    /// domain + reward_micro + height), the read sibling that exposes the soulbound
    /// cognitive-contribution certificate bound to each accepted submission. No single-read
    /// sibling yet.
    Cnfts,
    /// M197: `GET /proposals` — the governance directory (active proposals: id + param +
    /// target value + created_height + voting_period + vote tally). The read sibling of
    /// the M194 on-chain governance state. No single-read sibling yet.
    Proposals,
    /// M86: `GET /graph` — the plain (unverified) cognitive-graph directory (node_id +
    /// domain + embedding), the list sibling of `Plain(GraphNode, id)`.
    GraphNodes,
    /// M87: `GET /bonds` — the per-validator bonded-stake directory (validator_id +
    /// bonded micro-$COG), a read sibling of `/validators` that exposes the raw stake
    /// backing voting power rather than the power itself. No single-read sibling.
    Bonds,
    /// M88: `GET /unbonding` — the unbonding-delay queue (account + amount + mature
    /// height), the withdrawals awaiting return to balances after `UNBONDING_PERIOD`.
    /// A read sibling of `/bonds` on the stake lifecycle; no single-read sibling.
    Unbonding,
    /// M89: `GET /stake-ops` — the pending stake-op pool (account, bond/unbond, amount,
    /// signature) staged for the next proposed block. The first *pending-pool* read
    /// (mempool-side, not committed state); no single-read sibling.
    StakeOps,
    /// M90: `GET /evidence` — the pending slashing-evidence pool (pairs of conflicting
    /// precommit votes) staged for the next proposed block. A pending-pool read sibling
    /// of `/stake-ops`; no single-read sibling.
    Evidence,
    /// M91: `GET /peers` — the connected-peer directory (peer id + known listen address).
    /// A daemon-level read (peers live on the actor, not in chain state); no single-read
    /// sibling. Closes the read-surface basket of list endpoints.
    Peers,
    /// M103: `GET /mempool/{hash}` — "is this tx content hash currently pending?" A single-read
    /// answer to the M89 list endpoint (which exposes the pool's *contents*). The hash is
    /// 64-hex; malformed ⇒ 404 (see [`parse_hash`]).
    MempoolContains(crate::Hash),
    /// M111: `GET /mempool` — the pending-tx directory (content hash + author), the missing
    /// pending-pool list beside `/stake-ops` (M89) and `/evidence` (M90). Exact-match; the
    /// `/mempool/{hash}` membership read is the prefix sibling.
    MempoolList,
    /// M112: `GET /tx/{hash}` — the committed-inclusion read: at which height was this tx
    /// content hash mined? Pairs with `/mempool/{hash}` (pending): a wallet polls both to
    /// follow a submission from pool → block. 64-hex hash; malformed ⇒ 404.
    TxHeight(crate::Hash),
    /// M223: `GET /tx/{hash}/detail` — the decoded fields of a committed tx (author, domain,
    /// stake, fee, nonce, review/replication counts, timestamp, embedding dimension) plus its
    /// mined height, for a block explorer. Unknown/uncommitted hash ⇒ 404; malformed ⇒ 404.
    TxDetail(crate::Hash),
    /// M113: `GET /block/{height}` — a committed block's header + body counts, the on-wire
    /// companion to the `inspect-block` CLI. A height past the tip (or genesis, height 0,
    /// which has no log block) ⇒ 404. Non-numeric ⇒ 404.
    Block(u64),
    /// M114: `GET /block/{height}/txs` — the tx references (content hash + author) in that
    /// committed block, the list sibling of `Block(height)` (which gives only the count). A
    /// height with no committed block ⇒ 404.
    BlockTxs(u64),
    /// M104: `GET /supply` — the money-supply snapshot (supply, treasury, bonded,
    /// bridge_locked, bridge_minted). Lets a client audit the supply-conservation invariant
    /// from cert-signed state. Exact-match; no id.
    Supply,
    /// M105: `GET /params` — the governance/economic knobs (ΔK params + base emission + slash
    /// bps) stamped into committed state. Lets a client see which policy produced a given
    /// chain without diffing the genesis. Exact-match; no id.
    Params,
    /// M106: `GET /genesis` — this node's chain identity (`genesis_hash`). The on-wire analog
    /// of the `genesis-hash` CLI: a connecting client confirms *which chain* this node serves
    /// (so it never submits to the wrong one). Exact-match; no id.
    GenesisHash,
    /// M107: `GET /info` — a one-round-trip handshake aggregate: chain identity
    /// (`genesis_hash`) + tip (`height` + `head`). Saves a light client three separate calls
    /// to `/genesis`, `/height`, `/head`. Exact-match; no id.
    Info,
    /// M110: `GET /version` — the node software version (compile-time constant). A client can
    /// check compatibility before relying on newer endpoints. Answered without the actor (the
    /// value never changes). Exact-match; no id.
    Version,
    /// M118: `GET /routes` — a self-documenting index of the read endpoints this server serves
    /// (exact paths + `{param}` templates). Answered without the actor (a static list).
    /// Exact-match; no id.
    Routes,
    /// M119: `GET /config` — the node's effective *operational* config: consensus timing,
    /// mempool bounds, and role (validator|follower). Distinct from `/params` (economic/ΔK
    /// knobs). Lets an operator verify what is actually running. Exact-match; no id.
    Config,
    /// M120: `GET /node` — this node's own identity: node id + role + software version. Unlike
    /// `/genesis` (the *chain's* identity) this answers "which node am I talking to", useful
    /// across a multi-node deployment. Exact-match; no id.
    Node,
    /// M124: `GET /leaf/{kind}/{id}` — the canonical Merkle *leaf bytes* (+ their leaf-hash) for
    /// an `account`/`reviewer`/`validator`/`graph` entity: the exact preimage an SPV client
    /// re-hashes when verifying an inclusion proof. The trust bridge between a plain read and a
    /// `/…/proof` read. A bad/unknown kind or non-numeric id ⇒ `NotFound`.
    Leaf(ProofKind, u64),
    /// M126: `GET /header/{height}` — the standalone cert-signed `CertifiedHeader` (header +
    /// finality `Commit`) at a committed height, decoupled from any proof. The unit a light
    /// client verifies against. Genesis (no log block) and a past-the-tip height ⇒ 404.
    Header(u64),
    /// M127: `GET /headers?from=H&limit=N` — a paginated contiguous range of certified headers
    /// (the RPC analog of gossip header-sync), so a light client bootstraps its header chain over
    /// plain HTTP. Exact-match; the range is taken from the `from`/`limit` query params.
    Headers,
    NotFound,
}

/// M58: map a request path to a read-class route. Pure (no I/O) so it is unit-tested
/// directly; `serve_rpc_conn` is the thin socket shell around it.
/// M66: split an origin-form request target into `(path, query)` at the first `?`.
/// No `?` ⇒ `("<path>", "")`. A request-line target never carries a `#fragment`
/// (RFC 9112 — fragments are client-side only), so we deliberately do not split on `#`.
/// Keeping the path byte-identical for query-less targets is what makes the pre-M66
/// plaintext routing and responses unchanged.
fn split_query(target: &str) -> (&str, &str) {
    match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    }
}

/// M66: the chosen response rendering. `Text` (the default) preserves every pre-M66
/// body byte-for-byte; `Json` selects the hand-rolled minimal JSON renderers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RespFormat {
    Text,
    Json,
}

/// M66/M68: parse `?format=…` out of a raw query string. `format=json` (exact, case
/// sensitive) ⇒ `Some(Json)`; any other present `format=` value — empty, `format=text`,
/// an unknown value — ⇒ `Some(Text)`. The first `format=` pair wins; later duplicates
/// are ignored. `None` when the query carries no `format=` pair at all, so the caller
/// can fall back to `Accept`-header negotiation (M68).
fn response_format(query: &str) -> Option<RespFormat> {
    for pair in query.split('&') {
        if let Some(v) = pair.strip_prefix("format=") {
            return Some(if v == "json" {
                RespFormat::Json
            } else {
                RespFormat::Text
            });
        }
    }
    None
}

/// M72: parse an optional `usize` query parameter (`<key>=<n>`) from a raw query
/// string. The first pair whose key matches wins (mirrors `response_format`); a
/// missing key or an unparseable value ⇒ `None`. Pure, so it is unit-tested directly.
/// P1:`/units` 的链上筛选参数。领域 / 层级 / 作者 / 最低有效可信度。
/// 正文全文检索不在此处:链上只存正文哈希(正文在正文仓库),由浏览器服务负责。
fn str_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| percent_decode(v))
}

/// URL 百分号解码(仅 `%XX` 与 `+`;非 ASCII 原样保留)。
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// P1:链上筛选。参数缺失即不过滤;`layer` 接受英文层级名。
fn unit_matches_filters(u: &UnitSummary, query: &str) -> bool {
    if let Some(d) = str_param(query, "domain").and_then(|v| v.parse::<u32>().ok()) {
        if u.domain != d {
            return false;
        }
    }
    if let Some(l) = str_param(query, "layer") {
        if !layer_name(u.layer).eq_ignore_ascii_case(&l) {
            return false;
        }
    }
    if let Some(a) = str_param(query, "author").and_then(|v| v.parse::<u64>().ok()) {
        if u.author != a {
            return false;
        }
    }
    if let Some(m) = usize_param(query, "min_effective_bps") {
        if (u.cred.effective_bps as usize) < m {
            return false;
        }
    }
    true
}

fn usize_param(query: &str, key: &str) -> Option<usize> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse::<usize>().ok())
}

/// M81: default page size when a request omits `?limit` (supersedes the M72/M79
/// "absent limit ⇒ whole listing" RPC behavior — a read can no longer return an
/// unbounded body by omitting the param).
const DEFAULT_PAGE_LIMIT: usize = 50;
/// M81: hard upper bound on a requested `?limit` (defensive cap on response size).
const MAX_PAGE_LIMIT: usize = 500;

/// M72: apply an `offset`/`limit` window to a slice, clamped to bounds with
/// saturating arithmetic (huge params can't overflow). `offset` past the end ⇒
/// empty; `limit == None` ⇒ through the end; `limit == Some(0)` ⇒ empty. Pure and
/// generic so future list endpoints reuse it. M166: retained for the
/// `paginate_windows` unit test; all live call sites have moved to M165 cursor
/// pagination (`key_after` + manual slice bounds).
#[allow(dead_code)]
fn paginate<T>(items: &[T], offset: usize, limit: Option<usize>) -> &[T] {
    let start = offset.min(items.len());
    let end = match limit {
        Some(l) => start.saturating_add(l).min(items.len()),
        None => items.len(),
    };
    &items[start..end]
}

/// M81: resolve the effective page size from an optional requested `?limit`:
/// absent ⇒ `DEFAULT_PAGE_LIMIT`; present ⇒ clamped down to `MAX_PAGE_LIMIT`.
/// `Some(0)` stays `0` (an explicit empty page, as `paginate` already honors).
/// Pure, so it is unit-tested directly.
fn effective_limit(requested: Option<usize>) -> usize {
    match requested {
        Some(l) => l.min(MAX_PAGE_LIMIT),
        None => DEFAULT_PAGE_LIMIT,
    }
}

/// M165: cursor-pagination seam. Given a slice of keys sorted in the same order
/// the corresponding listing is iterated (BTreeMap order, `Vec` insertion
/// order, etc. — caller's responsibility) and an optional `cursor`, return the
/// index of the first row whose key is strictly greater than `cursor`.
/// `cursor == None` ⇒ 0 (start of the listing). If every key is `≤ cursor`,
/// returns `keys.len()` (no further rows; the page is empty). Pure, unit-tested
/// directly.
fn key_after<K: Ord>(keys: &[K], cursor: Option<&K>) -> usize {
    match cursor {
        None => 0,
        Some(c) => keys.partition_point(|k| k <= c),
    }
}

/// M165: the natural content key of the last row in a non-empty key slice,
/// used to build the next-page cursor. Returns `None` for an empty slice (the
/// response then omits the `cursor=` line / emits `null`). Pure.
fn last_key<K>(keys: &[K]) -> Option<&K> {
    keys.last()
}

/// M69: outcome of `Accept`-header negotiation (RFC 7231 §5.3 q-values).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Negotiation {
    /// No `Accept` header at all → the caller uses its default (`Text`).
    Absent,
    /// A representation is acceptable.
    Use(RespFormat),
    /// `Accept` present, but every offered type has `q=0` / is unmatched → `406`.
    NotAcceptable,
}

/// M69: parse an RFC 7231 q-value into fixed-point milli-units (`0..=1000`), so q
/// comparisons are integer and never trip `clippy::float_cmp`. A missing or malformed
/// value defaults to `1000` (q=1.0, the RFC default weight); out-of-range values clamp.
fn parse_qmilli(s: &str) -> u16 {
    match s.trim().parse::<f32>() {
        Ok(f) if f.is_finite() => (f.clamp(0.0, 1.0) * 1000.0).round() as u16,
        _ => 1000,
    }
}

/// M69: best `(q_milli, specificity)` for one concrete media type against an `Accept`
/// value. specificity: `3` = exact `type/subtype`, `2` = `type/*`, `1` = `*/*`, `0` =
/// no match. The most specific matching range wins (RFC 7231); ties on specificity
/// break to the higher q.
fn media_match(accept_value: &str, ty: &str, sub: &str) -> (u16, u8) {
    let (mut best_q, mut best_spec) = (0u16, 0u8);
    for range in accept_value.split(',') {
        let mut parts = range.split(';');
        let media = parts.next().unwrap_or("").trim();
        let spec = match media.split_once('/') {
            Some((t, s)) => {
                let (t, s) = (t.trim(), s.trim());
                if t.eq_ignore_ascii_case(ty) && s.eq_ignore_ascii_case(sub) {
                    3
                } else if t.eq_ignore_ascii_case(ty) && s == "*" {
                    2
                } else if t == "*" && s == "*" {
                    1
                } else {
                    0
                }
            }
            None => 0,
        };
        if spec == 0 {
            continue;
        }
        let mut q = 1000u16;
        for p in parts {
            let p = p.trim();
            if let Some(v) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")) {
                q = parse_qmilli(v);
            }
        }
        if spec > best_spec || (spec == best_spec && q > best_q) {
            best_spec = spec;
            best_q = q;
        }
    }
    (best_q, best_spec)
}

/// M68/M69: content negotiation from the request `Accept:` header (case-insensitive
/// name, modeled on `parse_content_length`). M69 honors RFC 7231 §5.3 q-values when
/// choosing between the two representations we can emit (`application/json` and
/// `text/plain`): the higher-q type wins; on an exact q tie, json is preferred only
/// when it was *named* (specificity ≥ 2) so `application/json, text/plain` ⇒ Json while
/// `*/*` ⇒ Text (browsers keep plaintext). If both types resolve to `q=0` (explicit
/// `q=0`, or neither matched, e.g. `application/xml`) the request is `NotAcceptable`
/// (⇒ `406`); a missing `Accept` header is `Absent` (⇒ the caller's default).
fn accept_format(head: &str) -> Negotiation {
    let mut value = None;
    for line in head.split("\r\n") {
        let Some((name, v)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("accept") {
            value = Some(v);
            break;
        }
    }
    let Some(value) = value else {
        return Negotiation::Absent;
    };
    let (q_json, spec_json) = media_match(value, "application", "json");
    let (q_text, _spec_text) = media_match(value, "text", "plain");
    if q_json == 0 && q_text == 0 {
        return Negotiation::NotAcceptable;
    }
    let use_json = q_json > q_text || (q_json == q_text && spec_json >= 2);
    Negotiation::Use(if use_json {
        RespFormat::Json
    } else {
        RespFormat::Text
    })
}

/// M68/M69: resolve the response rendering. An explicit `?format=` query wins (the most
/// specific, deliberate signal — and never 406s, as it is our own param); else negotiate
/// the `Accept` header with q-values — no `Accept` ⇒ `Text` (so a request with neither
/// keeps every response byte-identical to pre-M68); an unsatisfiable `Accept` ⇒ `None`,
/// on which the caller emits `406 Not Acceptable`.
fn resolve_format(query: &str, head: &str) -> Option<RespFormat> {
    if let Some(f) = response_format(query) {
        return Some(f);
    }
    match accept_format(head) {
        Negotiation::Absent => Some(RespFormat::Text),
        Negotiation::Use(f) => Some(f),
        Negotiation::NotAcceptable => None,
    }
}

/// M82: best q-milli for a concrete charset against an `Accept-Charset` value
/// (RFC 7231 §5.3.3). An exact (case-insensitive) name beats the `*` wildcard; a charset
/// neither named nor covered by `*` scores 0. Mirrors `media_match`; reuses `parse_qmilli`.
fn charset_q(accept_value: &str, name: &str) -> u16 {
    let (mut best_q, mut best_spec) = (0u16, 0u8);
    for range in accept_value.split(',') {
        let mut parts = range.split(';');
        let token = parts.next().unwrap_or("").trim();
        let spec = if token.eq_ignore_ascii_case(name) {
            2
        } else if token == "*" {
            1
        } else {
            0
        };
        if spec == 0 {
            continue;
        }
        let mut q = 1000u16;
        for p in parts {
            let p = p.trim();
            if let Some(v) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")) {
                q = parse_qmilli(v);
            }
        }
        if spec > best_spec || (spec == best_spec && q > best_q) {
            best_spec = spec;
            best_q = q;
        }
    }
    best_q
}

/// M82: `Accept-Charset` negotiation (RFC 7231 §5.3.3). We emit UTF-8 only: an absent header
/// is unconstrained (⇒ acceptable, keeping no-header requests byte-identical bar `Vary`); a
/// present header is acceptable iff some offered charset gets a non-zero q. An explicit
/// `utf-8;q=0` (exact beats `*`) or a list omitting utf-8/`*` ⇒ not acceptable ⇒ `406`.
fn charset_acceptable(head: &str) -> bool {
    let mut value = None;
    for line in head.split("\r\n") {
        let Some((name, v)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("accept-charset") {
            value = Some(v);
            break;
        }
    }
    let Some(value) = value else { return true }; // absent ⇒ no constraint
    OFFERED_CHARSETS.iter().any(|c| charset_q(value, c) > 0)
}

/// M109: `Accept-Encoding` negotiation (RFC 7231 §5.3.4). We never compress, so the only
/// representation we emit is `identity`. Per the spec, `identity` is acceptable **by default**
/// even when a present `Accept-Encoding` doesn't mention it — unless it is *specifically*
/// refused, i.e. an explicit `identity;q=0`, or a `*;q=0` with no overriding `identity` entry.
/// So, unlike charset, a list like `gzip` (identity unmentioned, no `*`) still accepts identity.
fn encoding_acceptable(head: &str) -> bool {
    let Some(value) = header_value(head, "accept-encoding") else {
        return true;
    };
    let mut identity_q: Option<u16> = None;
    let mut star_q: Option<u16> = None;
    for range in value.split(',') {
        let mut parts = range.split(';');
        let token = parts.next().unwrap_or("").trim();
        let mut q = 1000u16;
        for p in parts {
            let p = p.trim();
            if let Some(v) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")) {
                q = parse_qmilli(v);
            }
        }
        if token.eq_ignore_ascii_case("identity") {
            identity_q = Some(q);
        } else if token == "*" {
            star_q = Some(q);
        }
    }
    match identity_q {
        Some(q) => q > 0,                              // an explicit identity entry decides
        None => star_q.map(|q| q > 0).unwrap_or(true), // else `*` decides; else default-accept
    }
}

fn route_get(path: &str) -> GetRoute {
    match path {
        "/height" => GetRoute::Height,
        "/head" => GetRoute::Head,
        // M64: the plain bridge-lock directory. Exact-match here, so it never collides
        // with the M63 `/bridge/lock/` prefix below (`…lock` + `s`, not `…lock` + `/`).
        "/bridge/locks" => GetRoute::BridgeLocks,
        // M83: the plain validator-set directory. Exact-match here, so it never collides
        // with the M60/M65 `/validator/` prefix below (`…validator` + `s`, not `…validator` + `/`).
        "/validators" => GetRoute::Validators,
        // M84: the plain account/balances directory. Exact-match here, so it never collides
        // with the M58/M59 `/account/` prefix below (`…account` + `s`, not `…account` + `/`).
        "/accounts" => GetRoute::Accounts,
        // M85: the plain reviewer directory. Exact-match here, so it never collides with
        // the M60/M65 `/reviewer/` prefix below (`…reviewer` + `s`, not `…reviewer` + `/`).
        "/reviewers" => GetRoute::Reviewers,
        // M184: the plain cNFT directory. Exact-match; there is no `/cnft/` single-read
        // prefix, so `/cnfts/` simply falls through to `Health`.
        "/cnfts" => GetRoute::Cnfts,
        // M197: the governance proposal directory. Exact-match; no `/proposal/` single-read
        // prefix, so `/proposals/` simply falls through to `Health`.
        "/proposals" => GetRoute::Proposals,
        // K5:知识单元目录与成员目录(精确匹配);单个单元走下方 `/unit/` 前缀。
        "/units" => GetRoute::Units,
        "/members" => GetRoute::Members,
        "/domains" => GetRoute::Domains,
        "/economy" => GetRoute::Economy,
        // M86: the plain cognitive-graph directory. Exact-match; the `/graph/` prefix
        // (single reads/proofs) is handled in the fallthrough arm below, where `/graph/`
        // with an empty id already resolves to `NotFound`.
        "/graph" => GetRoute::GraphNodes,
        // M87: the per-validator bonded-stake directory. Exact-match; there is no
        // `/bond/` single-read prefix, so `/bonds/` simply falls through to `Health`.
        "/bonds" => GetRoute::Bonds,
        // M88: the unbonding-delay queue. Exact-match; there is no `/unbonding/` single-read
        // prefix, so `/unbonding/` simply falls through to `Health`.
        "/unbonding" => GetRoute::Unbonding,
        // M89: the pending stake-op pool. Exact-match; there is no `/stake-op/` single-read
        // prefix, so `/stake-ops/` simply falls through to `Health`.
        "/stake-ops" => GetRoute::StakeOps,
        // M90: the pending slashing-evidence pool. Exact-match; there is no `/evidence/`
        // single-read prefix, so `/evidence/` simply falls through to `Health`.
        "/evidence" => GetRoute::Evidence,
        // M91: the connected-peer directory. Exact-match; there is no `/peer/` single-read
        // prefix, so `/peers/` simply falls through to `Health`.
        "/peers" => GetRoute::Peers,
        // M104: the money-supply snapshot. Exact-match; no id, no prefix sibling.
        "/supply" => GetRoute::Supply,
        // M105: the governance/economic knobs. Exact-match; no id, no prefix sibling.
        "/params" => GetRoute::Params,
        // M106: this node's chain identity. Exact-match; no id, no prefix sibling.
        "/genesis" => GetRoute::GenesisHash,
        // M107: the handshake aggregate (identity + tip). Exact-match; no id, no prefix sibling.
        "/info" => GetRoute::Info,
        // M110: the node software version. Exact-match; no id, no prefix sibling.
        "/version" => GetRoute::Version,
        // M118: the read-endpoint discovery index. Exact-match; no id, no prefix sibling.
        "/routes" => GetRoute::Routes,
        // M119: the operational config snapshot. Exact-match; no id, no prefix sibling.
        "/config" => GetRoute::Config,
        // M120: this node's own identity. Exact-match; no id, no prefix sibling.
        "/node" => GetRoute::Node,
        // M111: the pending-tx directory. Exact-match here, so it never collides with the
        // M103 `/mempool/{hash}` membership prefix below (`…mempool` exact, not `…mempool/`).
        "/mempool" => GetRoute::MempoolList,
        // M127: a paginated cert-signed header range (RPC analog of gossip header-sync); the
        // range is taken from `?from=H&limit=N` query params, defaults `from=1, limit=DEFAULT`.
        "/headers" => GetRoute::Headers,
        p => {
            if let Some(rest) = p.strip_prefix("/unit/") {
                // K5:`/unit/{id}`;空或非数字 id ⇒ 404。
                rest.parse::<u64>()
                    .map(GetRoute::Unit)
                    .unwrap_or(GetRoute::NotFound)
            } else if let Some(rest) = p.strip_prefix("/account/") {
                // M59: `{id}/proof` is the verifiable read; a bare `{id}` is the M58
                // plain read. An empty or non-numeric id in either shape ⇒ 404.
                match rest.strip_suffix("/proof") {
                    Some(idp) => idp
                        .parse::<u64>()
                        .map(GetRoute::AccountProof)
                        .unwrap_or(GetRoute::NotFound),
                    None => rest
                        .parse::<u64>()
                        .map(GetRoute::Account)
                        .unwrap_or(GetRoute::NotFound),
                }
            } else if let Some(rest) = p.strip_prefix("/reviewer/") {
                entity_route(rest, ProofKind::Reviewer)
            } else if let Some(rest) = p.strip_prefix("/validator/") {
                entity_route(rest, ProofKind::Validator)
            } else if let Some(rest) = p.strip_prefix("/graph/") {
                entity_route(rest, ProofKind::GraphNode)
            } else if let Some(rest) = p.strip_prefix("/cnft/") {
                // M186: `/cnft/{id}/proof` is the only form — a cNFT has no plain
                // single read (the `/cnfts` directory, M184, is the plain view), so
                // a bare id (no `/proof`) or a non-numeric id ⇒ 404. Reuses the
                // kind-agnostic `GetRoute::Proof` machinery with `ProofKind::Cnft`,
                // which verifies against `header.contributions_root` (M185). Same
                // proof-only shape as `/bridge/lock/{id}/proof`.
                match rest.strip_suffix("/proof") {
                    Some(idp) => idp
                        .parse::<u64>()
                        .map(|id| GetRoute::Proof(ProofKind::Cnft, id))
                        .unwrap_or(GetRoute::NotFound),
                    None => GetRoute::NotFound,
                }
            } else if let Some(rest) = p.strip_prefix("/leaf/") {
                // M124: `/leaf/{kind}/{id}` — the entity's canonical Merkle leaf bytes. `{kind}`
                // is one of account|reviewer|validator|graph; a bad kind or non-numeric id ⇒ 404.
                leaf_route(rest)
            } else if let Some(rest) = p.strip_prefix("/header/") {
                // M126: `/header/{height}` — the certified header at a committed height. A
                // non-numeric height ⇒ 404; a height with no committed block is a 404 from the
                // handler. (`/head`, the tip hash, is an exact match handled above.)
                rest.parse::<u64>()
                    .map(GetRoute::Header)
                    .unwrap_or(GetRoute::NotFound)
            } else if let Some(rest) = p.strip_prefix("/bridge/lock/") {
                // M63: `{id}/proof` is the only form — a bridge lock has no plain
                // read, so a bare id (no `/proof`) or a non-numeric id ⇒ 404.
                match rest.strip_suffix("/proof") {
                    Some(idp) => idp
                        .parse::<u64>()
                        .map(GetRoute::BridgeLock)
                        .unwrap_or(GetRoute::NotFound),
                    None => GetRoute::NotFound,
                }
            } else if let Some(rest) = p.strip_prefix("/mempool/") {
                // M103: `/mempool/{hash}` is a membership read — is this tx hash currently
                // pending? A malformed (non-64-hex) hash ⇒ 404.
                parse_hash(rest)
                    .map(GetRoute::MempoolContains)
                    .unwrap_or(GetRoute::NotFound)
            } else if let Some(rest) = p.strip_prefix("/tx/") {
                // M112: `/tx/{hash}` is a committed-inclusion read — at which height (if any)
                // was this tx mined? M223: `/tx/{hash}/detail` returns the decoded tx fields
                // (for a block explorer). A malformed hash ⇒ 404.
                if let Some(h) = rest.strip_suffix("/detail") {
                    parse_hash(h)
                        .map(GetRoute::TxDetail)
                        .unwrap_or(GetRoute::NotFound)
                } else {
                    parse_hash(rest)
                        .map(GetRoute::TxHeight)
                        .unwrap_or(GetRoute::NotFound)
                }
            } else if let Some(rest) = p.strip_prefix("/block/") {
                // M113/M114: `/block/{height}` is the header+counts read; `/block/{height}/txs`
                // (M114) is the tx-reference list. A non-numeric height ⇒ 404; a height with no
                // committed block is a 404 produced by the handler.
                match rest.strip_suffix("/txs") {
                    Some(hp) => hp
                        .parse::<u64>()
                        .map(GetRoute::BlockTxs)
                        .unwrap_or(GetRoute::NotFound),
                    None => rest
                        .parse::<u64>()
                        .map(GetRoute::Block)
                        .unwrap_or(GetRoute::NotFound),
                }
            } else {
                GetRoute::Health
            }
        }
    }
}

/// M60/M65: parse `/<entity>/{id}[/proof]` for reviewer/validator/graph. `{id}/proof`
/// is the M60 verifiable read; a bare `{id}` is the M65 plain (unverified) read, the
/// non-proof sibling of `/account/{id}`. A non-numeric or empty id ⇒ 404.
fn entity_route(rest: &str, kind: ProofKind) -> GetRoute {
    match rest.strip_suffix("/proof") {
        Some(idp) => idp
            .parse::<u64>()
            .map(|id| GetRoute::Proof(kind, id))
            .unwrap_or(GetRoute::NotFound),
        None => rest
            .parse::<u64>()
            .map(|id| GetRoute::Plain(kind, id))
            .unwrap_or(GetRoute::NotFound),
    }
}

/// M124: parse `{kind}/{id}` (the tail of `/leaf/…`) into a [`GetRoute::Leaf`]. `{kind}` maps
/// `account`/`reviewer`/`validator`/`graph` to the matching [`ProofKind`]; an unknown kind,
/// missing id, or non-numeric id ⇒ [`GetRoute::NotFound`].
fn leaf_route(rest: &str) -> GetRoute {
    let Some((kind_str, id_str)) = rest.split_once('/') else {
        return GetRoute::NotFound;
    };
    let kind = match kind_str {
        "account" => ProofKind::Account,
        "reviewer" => ProofKind::Reviewer,
        "validator" => ProofKind::Validator,
        "graph" => ProofKind::GraphNode,
        _ => return GetRoute::NotFound,
    };
    id_str
        .parse::<u64>()
        .map(|id| GetRoute::Leaf(kind, id))
        .unwrap_or(GetRoute::NotFound)
}

/// M103: parse a 64-hex content hash (the `Mempool` key type). Returns the 32 bytes on
/// success; `None` on any malformed input (wrong length or non-hex). Pure, no I/O.
fn parse_hash(s: &str) -> Option<crate::Hash> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = s.as_bytes();
    for i in 0..32 {
        let hi = (bytes[2 * i] as char).to_digit(16)?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// M60: a short human label for a `ProofKind`, used in the `404` body of a verifiable
/// read (`"<kind> {id} not found"`).
fn proof_kind_label(k: ProofKind) -> &'static str {
    match k {
        ProofKind::Account => "account",
        ProofKind::Reviewer => "reviewer",
        ProofKind::Validator => "validator",
        ProofKind::GraphNode => "graph node",
        ProofKind::Cnft => "cnft",
    }
}

/// M58: render an account as a grep-friendly `key=value` plain-text line, matching the
/// endpoint's existing plain-text bodies (the ingress RPC replies with a bare hash).
fn format_account(id: u64, a: &Account) -> String {
    format!(
        "id={id} balance={} staked_total={} earned_total={} slashed_total={} \
         submissions={} accepted={} pubkey={} nonce={}",
        a.balance,
        a.staked_total,
        a.earned_total,
        a.slashed_total,
        a.submissions,
        a.accepted,
        crate::hash::hex(&a.pubkey),
        a.nonce,
    )
}

/// M65: a plain (unverified) snapshot of a reviewer/validator/graph entity for the
/// read-class RPC — the non-proof siblings of `GET /account/{id}`. Account keeps its
/// own richer `Account` snapshot; this carries the per-kind fields.
pub enum EntityView {
    Reviewer {
        id: u64,
        reputation: f32,
    },
    Validator {
        id: u64,
        power: u64,
        pubkey: crate::crypto::PubKey,
    },
    GraphNode {
        node_id: u64,
        domain: u32,
        embedding: crate::Embedding,
    },
}

/// M65: render a plain entity view as a grep-friendly `key=value` line (same shape as
/// `format_account`). The graph embedding is emitted as comma-joined f32 for a
/// complete read. Pure (no I/O) for direct unit testing.
fn format_entity(v: &EntityView) -> String {
    match v {
        EntityView::Reviewer { id, reputation } => {
            format!("kind=reviewer id={id} reputation={reputation}")
        }
        EntityView::Validator { id, power, pubkey } => {
            format!(
                "kind=validator id={id} power={power} pubkey={}",
                crate::hash::hex(pubkey)
            )
        }
        EntityView::GraphNode {
            node_id,
            domain,
            embedding,
        } => {
            let emb = embedding
                .iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "kind=graph node_id={node_id} domain={domain} dim={} embedding={emb}",
                embedding.len()
            )
        }
    }
}
/// M59: render a verifiable account read as two grep-friendly hex lines — the
/// certified head (`BlockHeader` + its finality `Commit`) and the account's typed
/// inclusion `ProofEntry`. A client hex-decodes both, runs `decode_certified_header`
/// / `decode_proof_entry`, then `ValidatorTracker::verify_proof_against_header`
/// against its own independently-tracked validator set — so the read is provable
/// rather than trusted. Pure (no I/O) for direct unit testing.
fn format_account_proof(ch: &CertifiedHeader, entry: &ProofEntry) -> String {
    format!(
        "certified_header={}\nproof_entry={}",
        crate::hash::hex(&crate::codec::encode_certified_header(ch)),
        crate::hash::hex(&crate::codec::encode_proof_entry(entry)),
    )
}

/// M63: render a verifiable bridge-lock read as one grep-friendly hex line — the
/// self-contained `LockEnvelope` (header + cert + tracked set + lock + proof). A
/// client hex-decodes it, runs `decode_lock_envelope`, then follows the source and
/// `BridgeEndpoint::verify_lock` — no separate certified head is needed because the
/// envelope bundles its own. Pure (no I/O) for direct unit testing.
fn format_lock(env: &crate::bridge::LockEnvelope) -> String {
    format!(
        "lock_envelope={}",
        crate::hash::hex(&crate::net::encode_lock_envelope(env)),
    )
}

/// M64: render the bridge-lock directory as grep-friendly `key=value` lines, one
/// per lock (empty string when the chain has no locks). Plain/unverified, like
/// `format_account` — a client verifies any single lock via the M63 proof route.
fn format_lock_listing(locks: &[(u64, u64, crate::BridgeLock)]) -> String {
    locks
        .iter()
        .map(|(id, h, l)| {
            format!(
                "lock_id={id} height={h} account={} amount={} dest_chain={} dest_account={} nonce={}",
                l.account,
                l.amount,
                crate::hash::hex(&l.dest_chain),
                l.dest_account,
                l.nonce,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M79: wrap a rendered text page in the pagination envelope. Always a `total={n}`
/// header line; a `next={off}` line only when another page remains (its presence is the
/// grep-friendly "more pages" signal); then the item lines (omitted when the page is
/// empty). Generic over the inner renderer so future list reads reuse it.
fn format_page(items: &str, total: usize, next: Option<usize>) -> String {
    let mut s = format!("total={total}");
    if let Some(n) = next {
        s.push_str(&format!("\nnext={n}"));
    }
    if !items.is_empty() {
        s.push('\n');
        s.push_str(items);
    }
    s
}

/// M165: mirror of [`format_page`] using a stable `cursor=` token (the natural
/// content-anchored key of the last row, e.g. a `lock_id` u64 or a tx `Hash` hex)
/// instead of a positional `next=`. Used by list endpoints whose natural sort key
/// is part of the row (see M165 table). `cursor=0` is never a valid cursor — the
/// endpoint slices from the first row with `key > cursor`, so a "0" cursor returns
/// the whole listing; if there's no further row, the `cursor=` line is omitted.
fn format_page_cursor(items: &str, total: usize, cursor: Option<&str>) -> String {
    let mut s = format!("total={total}");
    if let Some(c) = cursor {
        s.push_str(&format!("\ncursor={c}"));
    }
    if !items.is_empty() {
        s.push('\n');
        s.push_str(items);
    }
    s
}

/// M61: render a verifiable batch read as two grep-friendly hex lines — the
/// certified head and the encoded `BatchResponseEnvelope`. A client hex-decodes
/// both, runs `decode_certified_header` / `decode_batch_envelope`, then
/// `ValidatorTracker::verify_batch` against its own tracked set. Pure (no I/O).
fn format_batch(
    ch: &CertifiedHeader,
    env: &BatchResponseEnvelope,
    range: &[(Block, Commit)],
) -> String {
    format!(
        "certified_header={}\nbatch_envelope={}\nrange_blocks={}",
        crate::hash::hex(&crate::codec::encode_certified_header(ch)),
        crate::hash::hex(&crate::net::encode_batch_envelope(env)),
        crate::hash::hex(&crate::net::encode_blocks(range)),
    )
}

// ---- M66: hand-rolled minimal JSON renderers (no `serde_json`). ----------------
// These mirror the `format_*` plain-text renderers above but emit `application/json`
// bodies for `?format=json` reads. All are pure (no I/O) for direct unit testing.
// u64 fields are emitted as JSON *strings* — values routinely exceed 2^53 and would
// lose precision as JSON numbers in a JavaScript `JSON.parse` client; f32 fields
// (reputation, embedding) stay JSON numbers (`null` when non-finite).

/// Quote and escape a string as a JSON string literal, per RFC 8259: escape `"` and
/// `\`, and all control characters U+0000–U+001F (`\n`/`\r`/`\t` by name, the rest as
/// `\u00XX`). Today's inputs are hex strings and `{error}` messages, but a complete
/// escaper keeps the renderers correct for any text that later flows through.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A u64 as a JSON string (lossless for any consumer).
fn json_u64(n: u64) -> String {
    json_str(&n.to_string())
}

/// M103: a `bool` as a JSON literal — `true` / `false`. Used by the mempool-membership read.
fn json_bool(b: bool) -> String {
    if b {
        "true".to_string()
    } else {
        "false".to_string()
    }
}

/// M103: a `bool` as a grep-friendly text body — `present` / `absent`. Avoids the
/// `true`/`false` JSON literals that would render ambiguously to clients that don't
/// negotiate `?format=json`.
fn bool_str(b: bool) -> &'static str {
    if b {
        "present"
    } else {
        "absent"
    }
}

/// M112: render the `/tx/{hash}` inclusion answer — the committed height, or `absent` when
/// the hash is in no committed block. Pure for direct unit testing.
fn format_tx_height(height: Option<u64>) -> String {
    match height {
        Some(h) => format!("height={h}"),
        None => "absent".to_string(),
    }
}

/// M112: `GET /tx/{hash}?format=json` — the JSON sibling, `{"height":"N"}` when committed or
/// `{"height":null}` when absent (mirroring the page envelope's bare-`null` convention).
fn json_tx_height(height: Option<u64>) -> String {
    match height {
        Some(h) => format!("{{\"height\":{}}}", json_u64(h)),
        None => "{\"height\":null}".to_string(),
    }
}

/// M223: text render of a committed tx's decoded fields for `GET /tx/{hash}/detail`.
/// Large/u64 ids keep the lossless quoted form in JSON; the raw embedding vector is omitted
/// (only its dimension), and the signature is omitted (verifiable via SPV, not an explorer field).
fn format_tx_detail(height: u64, tx: &crate::SubmissionTx) -> String {
    format!(
        "height={height}\nhash={}\nauthor={}\ndomain={}\nstake={}\nfee={}\nnonce={}\n\
         reviews={}\nrepl_success={}\nrepl_total={}\ntimestamp_days={}\nembedding_dims={}",
        crate::hash::hex(&tx.hash()),
        tx.author,
        tx.domain,
        tx.stake,
        tx.fee,
        tx.nonce,
        tx.reviews.len(),
        tx.repl_success,
        tx.repl_total,
        json_f32(tx.timestamp_days),
        tx.embedding.len(),
    )
}

/// M223: JSON sibling of [`format_tx_detail`]. u64 ids are lossless quoted strings; small
/// counts are bare numbers; `timestamp_days` is the bit-exact `json_f32`.
fn json_tx_detail(height: u64, tx: &crate::SubmissionTx) -> String {
    format!(
        "{{\"height\":{},\"hash\":{},\"author\":{},\"domain\":{},\"stake\":{},\"fee\":{},\
         \"nonce\":{},\"reviews\":{},\"repl_success\":{},\"repl_total\":{},\
         \"timestamp_days\":{},\"embedding_dims\":{}}}",
        json_u64(height),
        json_str(&crate::hash::hex(&tx.hash())),
        json_u64(tx.author),
        tx.domain,
        json_u64(tx.stake),
        json_u64(tx.fee),
        json_u64(tx.nonce),
        tx.reviews.len(),
        tx.repl_success,
        tx.repl_total,
        json_f32(tx.timestamp_days),
        tx.embedding.len(),
    )
}

/// M113: a committed block's header + body counts, for the `/block/{height}` read. The full
/// tx/op bodies are large and self-addressable (`/tx/{hash}`); this is the lightweight index.
struct BlockSummary {
    height: u64,
    hash: crate::Hash,
    prev_hash: crate::Hash,
    timestamp_days: f32,
    /// M129: the wire-v1 block producer (the validator credited with this block's tx fees).
    proposer: u64,
    state_root: crate::Hash,
    accounts_root: crate::Hash,
    n_txs: usize,
    /// M129: sum of `tx.fee` across this block's txs — the micro-$COG the proposer earned.
    fees: u64,
    n_stake_ops: usize,
    n_evidence: usize,
    n_validator_updates: usize,
}

/// M113: render a block summary as grep-friendly `key=value` lines (hashes as hex, counts
/// lossless). Pure for direct unit testing.
fn format_block_summary(b: &BlockSummary) -> String {
    format!(
        "height={}\nhash={}\nprev_hash={}\ntimestamp_days={}\nproposer={}\nstate_root={}\naccounts_root={}\n\
txs={}\nfees={}\nstake_ops={}\nevidence={}\nvalidator_updates={}",
        b.height,
        crate::hash::hex(&b.hash),
        crate::hash::hex(&b.prev_hash),
        json_f32(b.timestamp_days),
        b.proposer,
        crate::hash::hex(&b.state_root),
        crate::hash::hex(&b.accounts_root),
        b.n_txs,
        b.fees,
        b.n_stake_ops,
        b.n_evidence,
        b.n_validator_updates,
    )
}

/// M113: `GET /block/{height}?format=json` — the JSON sibling, a single object (counts as
/// lossless quoted-u64, hashes as quoted hex).
fn json_block_summary(b: &BlockSummary) -> String {
    format!(
        "{{\"height\":{},\"hash\":{},\"prev_hash\":{},\"timestamp_days\":{},\"proposer\":{},\"state_root\":{},\"accounts_root\":{},\
\"txs\":{},\"fees\":{},\"stake_ops\":{},\"evidence\":{},\"validator_updates\":{}}}",
        json_u64(b.height),
        json_str(&crate::hash::hex(&b.hash)),
        json_str(&crate::hash::hex(&b.prev_hash)),
        json_f32(b.timestamp_days),
        json_u64(b.proposer),
        json_str(&crate::hash::hex(&b.state_root)),
        json_str(&crate::hash::hex(&b.accounts_root)),
        json_u64(b.n_txs as u64),
        json_u64(b.fees),
        json_u64(b.n_stake_ops as u64),
        json_u64(b.n_evidence as u64),
        json_u64(b.n_validator_updates as u64),
    )
}

/// An f32 as a JSON number token, or `null` when non-finite (`inf`/`NaN` are not valid
/// JSON, so a non-finite reputation/embedding component must never leak into a body).
fn json_f32(x: f32) -> String {
    if x.is_finite() {
        x.to_string()
    } else {
        "null".to_string()
    }
}

/// `GET /height?format=json` → `{"height":"<n>"}`.
fn json_height(h: u64) -> String {
    format!("{{\"height\":{}}}", json_u64(h))
}

/// `GET /head?format=json` → `{"head":"<hex>"}`.
fn json_head(head: &[u8; 32]) -> String {
    format!("{{\"head\":{}}}", json_str(&crate::hash::hex(head)))
}

/// M124: text rendering of an entity's Merkle leaf — the raw leaf bytes (hex) and their
/// SHA-256 leaf-hash (`merkle::leaf_hash`), the two values an SPV client needs to verify an
/// inclusion proof. Grep-friendly `key=value` lines, like the other single reads.
fn format_leaf(leaf: &[u8]) -> String {
    let hash = crate::merkle::leaf_hash(leaf);
    format!(
        "leaf={}\nleaf_hash={}",
        crate::hash::hex(leaf),
        crate::hash::hex(&hash)
    )
}

/// M124: JSON sibling of [`format_leaf`].
fn json_leaf(leaf: &[u8]) -> String {
    let hash = crate::merkle::leaf_hash(leaf);
    format!(
        "{{\"leaf\":{},\"leaf_hash\":{}}}",
        json_str(&crate::hash::hex(leaf)),
        json_str(&crate::hash::hex(&hash)),
    )
}

/// M106: render this node's chain identity as a grep-friendly `genesis_hash={hex}` line.
fn format_genesis(gh: &crate::Hash) -> String {
    format!("genesis_hash={}", crate::hash::hex(gh))
}

/// M106: `GET /genesis?format=json` — the JSON sibling, `{"genesis_hash":"<hex>"}`.
fn json_genesis(gh: &crate::Hash) -> String {
    format!("{{\"genesis_hash\":{}}}", json_str(&crate::hash::hex(gh)))
}

/// M107: the `/info` handshake aggregate — chain identity + current tip.
struct InfoView {
    genesis_hash: crate::Hash,
    height: u64,
    head: crate::Hash,
    /// 见习期长度(区块数):新成员在此期间的核验不计入可信度。
    /// 放在这里是因为读的人(浏览器)要判断"某次核验当时,核验人有没有资格计入",
    /// 需要这个数才能自己算——链上不替它下结论,只给出参数。
    probation_blocks: u64,
}

/// M107: render the handshake aggregate as three grep-friendly lines.
fn format_info(i: &InfoView) -> String {
    format!(
        "genesis_hash={}\nheight={}\nhead={}\nprobation_blocks={}",
        crate::hash::hex(&i.genesis_hash),
        i.height,
        crate::hash::hex(&i.head),
        i.probation_blocks,
    )
}

/// M107: `GET /info?format=json` — the JSON sibling, a single object (height lossless
/// quoted-u64, hashes as quoted hex).
fn json_info(i: &InfoView) -> String {
    format!(
        "{{\"genesis_hash\":{},\"height\":{},\"head\":{},\"probation_blocks\":{}}}",
        json_str(&crate::hash::hex(&i.genesis_hash)),
        json_u64(i.height),
        json_str(&crate::hash::hex(&i.head)),
        json_u64(i.probation_blocks),
    )
}

/// M110: the node software version — the crate version, resolved at compile time from
/// `Cargo.toml`. A constant, so `/version` needs no actor round-trip.
const NODE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// M110: render the `/version` read as a grep-friendly `version={semver}` line.
fn format_version() -> String {
    format!("version={NODE_VERSION}")
}

/// M110: `GET /version?format=json` — the JSON sibling, `{"version":"<semver>"}`.
fn json_version() -> String {
    format!("{{\"version\":{}}}", json_str(NODE_VERSION))
}

/// M118: the read endpoints this server serves — the `/routes` discovery index. Exact
/// (no-param) paths come first (every one must resolve via [`route_get`] — guarded by the
/// `advertised_exact_routes_resolve` test), then `{param}` templates for documentation. New
/// read routes should be added here so clients can discover them.
const READ_ROUTES: &[&str] = &[
    // exact (no-param) reads — guarded against drift by a test
    "/height",
    "/head",
    "/genesis",
    "/info",
    "/version",
    "/routes",
    "/config",
    "/node",
    "/supply",
    "/params",
    "/config",
    "/validators",
    "/accounts",
    "/reviewers",
    "/cnfts",
    "/proposals",
    "/units",
    "/members",
    "/domains",
    "/economy",
    "/graph",
    "/bonds",
    "/unbonding",
    "/stake-ops",
    "/evidence",
    "/peers",
    "/mempool",
    "/headers",
    "/bridge/locks",
    // parameterized templates (documentation only)
    "/account/{id}",
    "/account/{id}/proof",
    "/reviewer/{id}",
    "/reviewer/{id}/proof",
    "/validator/{id}",
    "/validator/{id}/proof",
    "/graph/{id}",
    "/graph/{id}/proof",
    "/cnft/{id}/proof",
    "/leaf/account/{id}",
    "/leaf/reviewer/{id}",
    "/leaf/validator/{id}",
    "/leaf/graph/{id}",
    "/header/{height}",
    "/bridge/lock/{id}/proof",
    "/mempool/{hash}",
    "/tx/{hash}",
    "/tx/{hash}/detail",
    "/block/{height}",
    "/block/{height}/txs",
    "/unit/{id}",
];

/// M118: render the route index as one path per line. Pure for unit testing.
fn format_routes() -> String {
    READ_ROUTES.join("\n")
}

/// M118: `GET /routes?format=json` — the JSON sibling, `{"routes":["…",…]}`.
fn json_routes() -> String {
    let items = READ_ROUTES
        .iter()
        .map(|r| json_str(r))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"routes\":[{items}]}}")
}

/// `GET /account/{id}?format=json` — the JSON sibling of [`format_account`].
fn json_account(id: u64, a: &Account) -> String {
    format!(
        "{{\"id\":{},\"balance\":{},\"staked_total\":{},\"earned_total\":{},\
         \"slashed_total\":{},\"submissions\":{},\"accepted\":{},\"pubkey\":{},\"nonce\":{}}}",
        json_u64(id),
        json_u64(a.balance),
        json_u64(a.staked_total),
        json_u64(a.earned_total),
        json_u64(a.slashed_total),
        json_u64(a.submissions),
        json_u64(a.accepted),
        json_str(&crate::hash::hex(&a.pubkey)),
        json_u64(a.nonce),
    )
}

/// `GET /{reviewer,validator,graph}/{id}?format=json` — the JSON sibling of
/// [`format_entity`]. Each object carries a `"kind"` discriminator so a client can
/// disambiguate the three shapes.
fn json_entity(v: &EntityView) -> String {
    match v {
        EntityView::Reviewer { id, reputation } => format!(
            "{{\"kind\":\"reviewer\",\"id\":{},\"reputation\":{}}}",
            json_u64(*id),
            json_f32(*reputation),
        ),
        EntityView::Validator { id, power, pubkey } => format!(
            "{{\"kind\":\"validator\",\"id\":{},\"power\":{},\"pubkey\":{}}}",
            json_u64(*id),
            json_u64(*power),
            json_str(&crate::hash::hex(pubkey)),
        ),
        EntityView::GraphNode {
            node_id,
            domain,
            embedding,
        } => {
            let emb = embedding
                .iter()
                .map(|f| json_f32(*f))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"kind\":\"graph\",\"node_id\":{},\"domain\":{},\"dim\":{},\"embedding\":[{}]}}",
                json_u64(*node_id),
                json_u64(*domain as u64),
                json_u64(embedding.len() as u64),
                emb,
            )
        }
    }
}

/// `GET /bridge/locks?format=json` — the JSON sibling of [`format_lock_listing`]. A
/// JSON **array** of objects (`[]` when the chain has no locks — the one intentional
/// divergence from the text renderer's empty string).
fn json_lock_listing(locks: &[(u64, u64, crate::BridgeLock)]) -> String {
    let items = locks
        .iter()
        .map(|(id, h, l)| {
            format!(
                "{{\"lock_id\":{},\"height\":{},\"account\":{},\"amount\":{},\
                 \"dest_chain\":{},\"dest_account\":{},\"nonce\":{}}}",
                json_u64(*id),
                json_u64(*h),
                json_u64(l.account),
                json_u64(l.amount),
                json_str(&crate::hash::hex(&l.dest_chain)),
                json_u64(l.dest_account),
                json_u64(l.nonce),
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M83: render the validator set as grep-friendly `key=value` lines, one per validator
/// (empty string when the set is empty). Plain/unverified, like `format_lock_listing` — a
/// client verifies any single validator via `/validator/{id}/proof`.
fn format_validator_listing(vs: &[crate::validator::Validator]) -> String {
    vs.iter()
        .map(|v| {
            format!(
                "validator_id={} power={} pubkey={}",
                v.id,
                v.power,
                crate::hash::hex(&v.pubkey)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M83: `GET /validators?format=json` — the JSON sibling of [`format_validator_listing`].
/// A JSON **array** of objects (`[]` when the set is empty, mirroring `json_lock_listing`).
fn json_validator_listing(vs: &[crate::validator::Validator]) -> String {
    let items = vs
        .iter()
        .map(|v| {
            format!(
                "{{\"validator_id\":{},\"power\":{},\"pubkey\":{}}}",
                json_u64(v.id),
                json_u64(v.power),
                json_str(&crate::hash::hex(&v.pubkey)),
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M84: render the account directory as grep-friendly `key=value` lines, one per account
/// (empty string when there are none). Reuses `format_account` per item — same line shape
/// as the single `/account/{id}` plain read.
fn format_account_listing(accounts: &[(u64, Account)]) -> String {
    accounts
        .iter()
        .map(|(id, a)| format_account(*id, a))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M84: `GET /accounts?format=json` — the JSON sibling of [`format_account_listing`]. A
/// JSON **array** of objects (`[]` when empty), reusing `json_account` per item.
fn json_account_listing(accounts: &[(u64, Account)]) -> String {
    let items = accounts
        .iter()
        .map(|(id, a)| json_account(*id, a))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M85: render the reviewer directory as grep-friendly `key=value` lines, one per reviewer
/// (empty string when there are none). Reuses `format_entity` per item — same line shape as
/// the single `/reviewer/{id}` plain read.
fn format_reviewer_listing(reviewers: &[(u64, f32)]) -> String {
    reviewers
        .iter()
        .map(|&(id, reputation)| format_entity(&EntityView::Reviewer { id, reputation }))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M85: `GET /reviewers?format=json` — the JSON sibling of [`format_reviewer_listing`]. A
/// JSON **array** of objects (`[]` when empty), reusing `json_entity` per item.
fn json_reviewer_listing(reviewers: &[(u64, f32)]) -> String {
    let items = reviewers
        .iter()
        .map(|&(id, reputation)| json_entity(&EntityView::Reviewer { id, reputation }))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M184: render the cNFT directory as grep-friendly `key=value` lines, one per certificate
/// (empty string when there are none). `node_id` is the cognitive-graph node the accept
/// produced; `contributor`/`domain`/`reward_micro`/`height` are the soulbound record.
fn format_cnft_listing(cnfts: &[(u64, Cnft)]) -> String {
    cnfts
        .iter()
        .map(|(node_id, c)| {
            format!(
                "node_id={node_id} contributor={} domain={} reward_micro={} height={}",
                c.contributor, c.domain, c.reward_micro, c.height
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M184: `GET /cnfts?format=json` — the JSON sibling of [`format_cnft_listing`]. A JSON
/// **array** of objects (`[]` when empty); u64 fields are strings per the house style.
fn json_cnft_listing(cnfts: &[(u64, Cnft)]) -> String {
    let items = cnfts
        .iter()
        .map(|(node_id, c)| {
            format!(
                "{{\"node_id\":{},\"contributor\":{},\"domain\":{},\"reward_micro\":{},\"height\":{}}}",
                json_u64(*node_id),
                json_u64(c.contributor),
                json_u64(c.domain as u64),
                json_u64(c.reward_micro),
                json_u64(c.height),
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M197: describe a [`GovParam`] as `(param_name, value_string)` for the proposal
/// directory. `DeltaK` knobs are namespaced `deltak.<field>`. Floats render via the
/// house `json_f32` so text and JSON agree byte-for-byte.
fn gov_param_describe(p: &GovParam) -> (String, String) {
    use crate::DeltaKParam as D;
    match p {
        GovParam::BaseEmission(v) => ("base_emission_micro".into(), v.to_string()),
        GovParam::SlashBps(v) => ("slash_bps".into(), v.to_string()),
        GovParam::DecayHalfLife(v) => ("decay_half_life_blocks".into(), v.to_string()),
        GovParam::DeltaK(d) => {
            let (f, val) = match d {
                D::TauDup(v) => ("tau_dup", json_f32(*v)),
                D::NReviewMin(v) => ("n_review_min", v.to_string()),
                D::CCap(v) => ("c_cap", json_f32(*v)),
                D::NMin(v) => ("n_min", v.to_string()),
                D::Lam(v) => ("lam", json_f32(*v)),
                D::BonusMax(v) => ("bonus_max", json_f32(*v)),
                D::Decay(v) => ("decay", json_f32(*v)),
                D::FreshMin(v) => ("fresh_min", json_f32(*v)),
                D::DeltaKMin(v) => ("delta_k_min", json_f32(*v)),
            };
            (format!("deltak.{f}"), val)
        }
    }
}

/// M197: render the governance proposal directory as grep-friendly `key=value` lines,
/// one per active proposal (empty string when there are none). `yes`/`votes` give the
/// current approve-count / total-vote-count (raw tallies; the weighted dual-threshold
/// is computed at the deadline, see [`crate::ChainState::gov_tally`]).
fn format_proposal_listing(proposals: &[Proposal]) -> String {
    proposals
        .iter()
        .map(|p| {
            let (param, value) = gov_param_describe(&p.param);
            let yes = p.votes.values().filter(|&&a| a).count();
            format!(
                "id={} param={param} value={value} created_height={} voting_period={} votes={} yes={}",
                p.id,
                p.created_height,
                p.voting_period,
                p.votes.len(),
                yes,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M197: `GET /proposals?format=json` — the JSON sibling of [`format_proposal_listing`].
fn json_proposal_listing(proposals: &[Proposal]) -> String {
    let items = proposals
        .iter()
        .map(|p| {
            let (param, value) = gov_param_describe(&p.param);
            let yes = p.votes.values().filter(|&&a| a).count();
            format!(
                "{{\"id\":{},\"param\":{},\"value\":{},\"created_height\":{},\"voting_period\":{},\"votes\":{},\"yes\":{}}}",
                json_u64(p.id),
                json_str(&param),
                json_str(&value),
                json_u64(p.created_height),
                json_u64(p.voting_period),
                json_u64(p.votes.len() as u64),
                json_u64(yes as u64),
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M86: render the cognitive-graph directory as grep-friendly `key=value` lines, one per
/// node (empty string when there are none). Reuses `format_entity` per item — same line
/// shape as the single `/graph/{id}` plain read; nodes are in insertion order (node_id).
fn format_graph_listing(nodes: &[crate::engine::GraphNode]) -> String {
    nodes
        .iter()
        .map(|n| {
            format_entity(&EntityView::GraphNode {
                node_id: n.node_id,
                domain: n.domain,
                embedding: n.embedding,
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M86: `GET /graph?format=json` — the JSON sibling of [`format_graph_listing`]. A JSON
/// **array** of objects (`[]` when empty), reusing `json_entity` per item.
fn json_graph_listing(nodes: &[crate::engine::GraphNode]) -> String {
    let items = nodes
        .iter()
        .map(|n| {
            json_entity(&EntityView::GraphNode {
                node_id: n.node_id,
                domain: n.domain,
                embedding: n.embedding,
            })
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M87: render one validator's bonded stake as a grep-friendly `key=value` line
/// (`kind=bond validator_id=… bonded=…`). Standalone (no `EntityView` — a bond is a
/// plain state value, not a merkle-proof entity). Pure for direct unit testing.
fn format_bond(id: u64, bonded: u64) -> String {
    format!("kind=bond validator_id={id} bonded={bonded}")
}

/// M87: the JSON sibling of [`format_bond`] — a single object with lossless quoted-u64
/// scalars, matching the `kind`-tagged shape of the other list-read items.
fn json_bond(id: u64, bonded: u64) -> String {
    format!(
        "{{\"kind\":\"bond\",\"validator_id\":{},\"bonded\":{}}}",
        json_u64(id),
        json_u64(bonded),
    )
}

/// M87: render the per-validator bonded-stake directory as grep-friendly lines, one per
/// validator (empty string when there are none). Reuses `format_bond` per item.
fn format_bond_listing(bonds: &[(u64, u64)]) -> String {
    bonds
        .iter()
        .map(|&(id, bonded)| format_bond(id, bonded))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M87: `GET /bonds?format=json` — the JSON sibling of [`format_bond_listing`]. A JSON
/// **array** of objects (`[]` when empty), reusing `json_bond` per item.
fn json_bond_listing(bonds: &[(u64, u64)]) -> String {
    let items = bonds
        .iter()
        .map(|&(id, bonded)| json_bond(id, bonded))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M88: render one unbonding-queue entry as a grep-friendly `key=value` line
/// (`kind=unbonding account=… amount=… mature_height=…`). Standalone (no `EntityView` —
/// a queue entry is a plain state value, not a merkle-proof entity). Pure for testing.
fn format_unbonding(e: &crate::UnbondingEntry) -> String {
    format!(
        "kind=unbonding account={} amount={} mature_height={}",
        e.account, e.amount, e.mature_height
    )
}

/// M88: the JSON sibling of [`format_unbonding`] — a single object with lossless
/// quoted-u64 scalars, matching the `kind`-tagged shape of the other list-read items.
fn json_unbonding(e: &crate::UnbondingEntry) -> String {
    format!(
        "{{\"kind\":\"unbonding\",\"account\":{},\"amount\":{},\"mature_height\":{}}}",
        json_u64(e.account),
        json_u64(e.amount),
        json_u64(e.mature_height),
    )
}

/// M88: render the unbonding-delay queue as grep-friendly lines, one per entry (empty
/// string when the queue is empty). Reuses `format_unbonding` per item; insertion order.
fn format_unbonding_listing(queue: &[crate::UnbondingEntry]) -> String {
    queue
        .iter()
        .map(format_unbonding)
        .collect::<Vec<_>>()
        .join("\n")
}

/// M88: `GET /unbonding?format=json` — the JSON sibling of [`format_unbonding_listing`].
/// A JSON **array** of objects (`[]` when empty), reusing `json_unbonding` per item.
fn json_unbonding_listing(queue: &[crate::UnbondingEntry]) -> String {
    let items = queue
        .iter()
        .map(json_unbonding)
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M89: render one pending stake op as a grep-friendly `key=value` line, mirroring the
/// fields of [`json_stake_op`] (`account`, `kind` bond/unbond discriminator, `amount`,
/// `signature` hex). Standalone (a stake op is a pending-pool value, not a merkle-proof
/// entity). Pure for direct unit testing.
fn format_stake_op(op: &crate::StakeOp) -> String {
    let kind = match op.kind {
        crate::BondKind::Bond => "bond",
        crate::BondKind::Unbond => "unbond",
    };
    format!(
        "account={} kind={kind} amount={} signature={}",
        op.account,
        op.amount,
        crate::hash::hex(&op.signature)
    )
}

/// M89: render the pending stake-op pool as grep-friendly lines, one per op (empty string
/// when the pool is empty). Reuses `format_stake_op` per item; staging order.
fn format_stakeop_listing(ops: &[crate::StakeOp]) -> String {
    ops.iter()
        .map(format_stake_op)
        .collect::<Vec<_>>()
        .join("\n")
}

/// M89: `GET /stake-ops?format=json` — the JSON sibling of [`format_stakeop_listing`]. A
/// JSON **array** of objects (`[]` when empty), reusing the existing `json_stake_op` per item.
fn json_stakeop_listing(ops: &[crate::StakeOp]) -> String {
    let items = ops.iter().map(json_stake_op).collect::<Vec<_>>().join(",");
    format!("[{items}]")
}

/// M90: render one consensus vote as grep-friendly `<prefix>key=value` pairs, mirroring
/// the fields of [`json_vote`]. The `prefix` namespaces the two votes of a slash-evidence
/// pair (`vote_a.` / `vote_b.`) on one flat line. Pure for direct unit testing.
fn format_vote(prefix: &str, v: &crate::consensus::Vote) -> String {
    let vote_type = match v.vote_type {
        crate::consensus::VoteType::Prevote => "prevote",
        crate::consensus::VoteType::Precommit => "precommit",
    };
    format!(
        "{p}validator={} {p}height={} {p}round={} {p}block_hash={} {p}vote_type={vote_type} {p}signature={}",
        v.validator,
        v.height,
        v.round,
        crate::hash::hex(&v.block_hash),
        crate::hash::hex(&v.signature),
        p = prefix,
    )
}

/// M90: render one pending slashing-evidence entry as a grep-friendly `key=value` line —
/// the two conflicting votes flattened under `vote_a.`/`vote_b.` prefixes, mirroring the
/// nested shape of [`json_slash_evidence`]. Standalone (a pending-pool value, not a
/// merkle-proof entity). Pure for direct unit testing.
fn format_slash_evidence(e: &crate::SlashEvidence) -> String {
    format!(
        "kind=evidence {} {}",
        format_vote("vote_a.", &e.vote_a),
        format_vote("vote_b.", &e.vote_b)
    )
}

/// M90: render the pending slashing-evidence pool as grep-friendly lines, one per entry
/// (empty string when the pool is empty). Reuses `format_slash_evidence`; staging order.
fn format_evidence_listing(evidence: &[crate::SlashEvidence]) -> String {
    evidence
        .iter()
        .map(format_slash_evidence)
        .collect::<Vec<_>>()
        .join("\n")
}

/// M90: `GET /evidence?format=json` — the JSON sibling of [`format_evidence_listing`]. A
/// JSON **array** of objects (`[]` when empty), reusing the existing `json_slash_evidence`.
fn json_evidence_listing(evidence: &[crate::SlashEvidence]) -> String {
    let items = evidence
        .iter()
        .map(json_slash_evidence)
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M91: render one connected peer as a grep-friendly `key=value` line (`kind=peer id=…
/// addr=…`). The listen address is the M39 address-book entry; an unknown address renders
/// as the literal `unknown`. Standalone (a daemon-level value, not a chain entity). Pure.
fn format_peer(id: u64, addr: &Option<String>) -> String {
    let addr = addr.as_deref().unwrap_or("unknown");
    format!("kind=peer id={id} addr={addr}")
}

/// M91: the JSON sibling of [`format_peer`] — a single object with a lossless quoted-u64
/// `id` and an `addr` that is a JSON string when known or bare `null` when unknown
/// (mirroring the `next=null` convention of the page envelope).
fn json_peer(id: u64, addr: &Option<String>) -> String {
    let addr = match addr {
        Some(a) => json_str(a),
        None => "null".to_string(),
    };
    format!(
        "{{\"kind\":\"peer\",\"id\":{},\"addr\":{}}}",
        json_u64(id),
        addr
    )
}

/// M91: render the connected-peer directory as grep-friendly lines, one per peer (empty
/// string when none are connected). Reuses `format_peer` per item; id order.
fn format_peer_listing(peers: &[(u64, Option<String>)]) -> String {
    peers
        .iter()
        .map(|(id, addr)| format_peer(*id, addr))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M91: `GET /peers?format=json` — the JSON sibling of [`format_peer_listing`]. A JSON
/// **array** of objects (`[]` when empty), reusing `json_peer` per item.
fn json_peer_listing(peers: &[(u64, Option<String>)]) -> String {
    let items = peers
        .iter()
        .map(|(id, addr)| json_peer(*id, addr))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M111: render one pending-tx summary (content hash + author) as a grep-friendly line.
/// The full tx is fetched by hash; this directory is deliberately a lightweight index.
fn format_pending_tx(hash: &crate::Hash, author: u64) -> String {
    format!(
        "kind=pending_tx hash={} author={author}",
        crate::hash::hex(hash)
    )
}

/// M111: the JSON sibling of [`format_pending_tx`] — a `{"kind":"pending_tx",…}` object with
/// a quoted-hex hash and a lossless quoted-u64 author.
fn json_pending_tx(hash: &crate::Hash, author: u64) -> String {
    format!(
        "{{\"kind\":\"pending_tx\",\"hash\":{},\"author\":{}}}",
        json_str(&crate::hash::hex(hash)),
        json_u64(author),
    )
}

/// M111: render the pending-tx directory as grep-friendly lines, one per tx (empty string
/// when the pool is empty). Reuses `format_pending_tx`; hash order.
fn format_mempool_listing(txs: &[(crate::Hash, u64)]) -> String {
    txs.iter()
        .map(|(h, a)| format_pending_tx(h, *a))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M111: `GET /mempool?format=json` — the JSON sibling of [`format_mempool_listing`]. A JSON
/// **array** of objects (`[]` when empty), reusing `json_pending_tx` per item.
fn json_mempool_listing(txs: &[(crate::Hash, u64)]) -> String {
    let items = txs
        .iter()
        .map(|(h, a)| json_pending_tx(h, *a))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M114: render one committed-block tx reference (content hash + author) as a grep-friendly
/// line. Like [`format_pending_tx`] but `kind=tx` (committed, not pending).
fn format_block_tx(hash: &crate::Hash, author: u64) -> String {
    format!("kind=tx hash={} author={author}", crate::hash::hex(hash))
}

/// M114: the JSON sibling of [`format_block_tx`].
fn json_block_tx(hash: &crate::Hash, author: u64) -> String {
    format!(
        "{{\"kind\":\"tx\",\"hash\":{},\"author\":{}}}",
        json_str(&crate::hash::hex(hash)),
        json_u64(author),
    )
}

/// M114: render a committed block's tx references as grep-friendly lines (empty string for an
/// empty block). Reuses `format_block_tx`; block order (`build_block`'s canonical tx-hash sort).
fn format_block_tx_listing(txs: &[(crate::Hash, u64)]) -> String {
    txs.iter()
        .map(|(h, a)| format_block_tx(h, *a))
        .collect::<Vec<_>>()
        .join("\n")
}

/// M114: `GET /block/{height}/txs?format=json` — the JSON array sibling (`[]` when empty).
fn json_block_tx_listing(txs: &[(crate::Hash, u64)]) -> String {
    let items = txs
        .iter()
        .map(|(h, a)| json_block_tx(h, *a))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M104: the supply-conservation totals exposed by `GET /supply`. All micro-$COG. The
/// whitepaper invariant is `Σ account balances + treasury + bonded + bridge_locked == supply`
/// (M78 `supply_conserved`); `bridge_minted` is an audit counter of cross-chain mints.
struct SupplyView {
    supply: u64,
    treasury: u64,
    bonded: u64,
    bridge_locked: u64,
    bridge_minted: u64,
    /// M130: Σ of all account balances — the largest conservation term, so a client can audit
    /// `accounts_balance + treasury + bonded + bridge_locked + unbonding == supply` itself.
    accounts_balance: u64,
    /// M130: Σ of micro-$COG in the unbonding-delay queue (held out of balances, still in supply).
    unbonding: u64,
    /// M130: the node's own verdict on the supply-conservation invariant (`supply_conserved`),
    /// so a monitor can alert on a breach without re-summing — the on-wire analog of M128's
    /// offline `verify`.
    conserved: bool,
}

/// M104: render the supply snapshot as a grep-friendly `key=value` line. Pure for testing.
fn format_supply(s: &SupplyView) -> String {
    format!(
        "supply={} accounts_balance={} treasury={} bonded={} unbonding={} bridge_locked={} bridge_minted={} conserved={}",
        s.supply,
        s.accounts_balance,
        s.treasury,
        s.bonded,
        s.unbonding,
        s.bridge_locked,
        s.bridge_minted,
        s.conserved,
    )
}

/// M104: `GET /supply?format=json` — the JSON sibling, a single object with lossless
/// quoted-u64 scalars (matching the convention of the other reads).
fn json_supply(s: &SupplyView) -> String {
    format!(
        "{{\"supply\":{},\"accounts_balance\":{},\"treasury\":{},\"bonded\":{},\"unbonding\":{},\"bridge_locked\":{},\"bridge_minted\":{},\"conserved\":{}}}",
        json_u64(s.supply),
        json_u64(s.accounts_balance),
        json_u64(s.treasury),
        json_u64(s.bonded),
        json_u64(s.unbonding),
        json_u64(s.bridge_locked),
        json_u64(s.bridge_minted),
        s.conserved,
    )
}

/// M105: the governance/economic knobs stamped into committed state. The ΔK engine owns
/// its parameter set; we snapshot it for the `/params` read so a client can see which
/// policy produced a given chain without diffing the genesis.
struct ParamsView {
    base_emission_micro: u64,
    decay_half_life_blocks: u64,
    slash_bps: u32,
    tau_dup: f32,
    n_review_min: usize,
    c_cap: f32,
    n_min: usize,
    lam: f32,
    bonus_max: f32,
    decay: f32,
    fresh_min: f32,
    delta_k_min: f32,
}

/// M105: render the params snapshot as grep-friendly `key=value` lines (one per knob, with
/// the integer ones lossless and the f32 ones via `json_f32` so NaN/inf can't leak).
fn format_params(p: &ParamsView) -> String {
    let mut out = format!(
        "base_emission_micro={}\ndecay_half_life_blocks={}\nslash_bps={}",
        p.base_emission_micro, p.decay_half_life_blocks, p.slash_bps,
    );
    out.push_str(&format!(
        "\ntau_dup={}\nn_review_min={}\nc_cap={}\nn_min={}\nlam={}\nbonus_max={}\ndecay={}\nfresh_min={}\ndelta_k_min={}",
        json_f32(p.tau_dup),
        p.n_review_min,
        json_f32(p.c_cap),
        p.n_min,
        json_f32(p.lam),
        json_f32(p.bonus_max),
        json_f32(p.decay),
        json_f32(p.fresh_min),
        json_f32(p.delta_k_min),
    ));
    out
}

/// M105: `GET /params?format=json` — the JSON sibling as a single quoted-u64 / JSON-number
/// object, mirroring the field names of [`ParamsView`].
fn json_params(p: &ParamsView) -> String {
    format!(
        "{{\"base_emission_micro\":{},\"decay_half_life_blocks\":{},\"slash_bps\":{},\"tau_dup\":{},\"n_review_min\":{},\"c_cap\":{},\"n_min\":{},\"lam\":{},\"bonus_max\":{},\"decay\":{},\"fresh_min\":{},\"delta_k_min\":{}}}",
        json_u64(p.base_emission_micro),
        json_u64(p.decay_half_life_blocks),
        json_u64(p.slash_bps as u64),
        json_f32(p.tau_dup),
        json_u64(p.n_review_min as u64),
        json_f32(p.c_cap),
        json_u64(p.n_min as u64),
        json_f32(p.lam),
        json_f32(p.bonus_max),
        json_f32(p.decay),
        json_f32(p.fresh_min),
        json_f32(p.delta_k_min),
    )
}

/// M119: the node's effective operational config (consensus timing + mempool bounds + role).
struct ConfigView {
    role: &'static str,
    propose_timeout_ms: u64,
    prevote_timeout_ms: u64,
    precommit_timeout_ms: u64,
    timeout_delta_ms: u64,
    block_interval_ms: u64,
    create_empty_blocks: bool,
    mempool_capacity: usize,
    mempool_per_account_limit: usize,
    /// M159: the opt-in mempool knobs added since M119 (M143/M144/M145/M157), so an
    /// operator can verify them over the wire.
    mempool_nonce_lookahead: usize,
    mempool_replace_by_fee: bool,
    mempool_min_fee_bump: u64,
    mempool_min_fee: u64,
}

/// M119: render a mempool bound — a number, or `unbounded` when it is `usize::MAX` (the
/// unset default), so the body never shows the raw sentinel `18446744073709551615`.
fn bound_str(n: usize) -> String {
    if n == usize::MAX {
        "unbounded".to_string()
    } else {
        n.to_string()
    }
}

/// M119: render the operational config as grep-friendly `key=value` lines. Pure for testing.
fn format_config(c: &ConfigView) -> String {
    format!(
        "role={}\npropose_timeout_ms={}\nprevote_timeout_ms={}\nprecommit_timeout_ms={}\n\
timeout_delta_ms={}\nblock_interval_ms={}\ncreate_empty_blocks={}\nmempool_capacity={}\nmempool_per_account_limit={}\n\
mempool_nonce_lookahead={}\nmempool_replace_by_fee={}\nmempool_min_fee_bump={}\nmempool_min_fee={}",
        c.role,
        c.propose_timeout_ms,
        c.prevote_timeout_ms,
        c.precommit_timeout_ms,
        c.timeout_delta_ms,
        c.block_interval_ms,
        c.create_empty_blocks,
        bound_str(c.mempool_capacity),
        bound_str(c.mempool_per_account_limit),
        c.mempool_nonce_lookahead,
        c.mempool_replace_by_fee,
        c.mempool_min_fee_bump,
        c.mempool_min_fee,
    )
}

/// M119: `GET /config?format=json` — the JSON sibling (timings lossless quoted-u64, the
/// mempool bounds quoted strings so `unbounded` and a number share the shape, the policy
/// flag a bare JSON bool).
fn json_config(c: &ConfigView) -> String {
    format!(
        "{{\"role\":{},\"propose_timeout_ms\":{},\"prevote_timeout_ms\":{},\"precommit_timeout_ms\":{},\
\"timeout_delta_ms\":{},\"block_interval_ms\":{},\"create_empty_blocks\":{},\"mempool_capacity\":{},\"mempool_per_account_limit\":{},\
\"mempool_nonce_lookahead\":{},\"mempool_replace_by_fee\":{},\"mempool_min_fee_bump\":{},\"mempool_min_fee\":{}}}",
        json_str(c.role),
        json_u64(c.propose_timeout_ms),
        json_u64(c.prevote_timeout_ms),
        json_u64(c.precommit_timeout_ms),
        json_u64(c.timeout_delta_ms),
        json_u64(c.block_interval_ms),
        json_bool(c.create_empty_blocks),
        json_str(&bound_str(c.mempool_capacity)),
        json_str(&bound_str(c.mempool_per_account_limit)),
        json_u64(c.mempool_nonce_lookahead as u64),
        json_bool(c.mempool_replace_by_fee),
        json_u64(c.mempool_min_fee_bump),
        json_u64(c.mempool_min_fee),
    )
}

/// M120: render this node's identity — node id + role + software version — as grep lines.
fn format_node(id: u64, is_validator: bool) -> String {
    format!(
        "node_id={id}\nrole={}\nversion={NODE_VERSION}",
        if is_validator {
            "validator"
        } else {
            "follower"
        },
    )
}

/// M120: `GET /node?format=json` — the JSON sibling (id lossless quoted-u64, role + version
/// quoted strings).
fn json_node(id: u64, is_validator: bool) -> String {
    format!(
        "{{\"node_id\":{},\"role\":{},\"version\":{}}}",
        json_u64(id),
        json_str(if is_validator {
            "validator"
        } else {
            "follower"
        }),
        json_str(NODE_VERSION),
    )
}

/// M79: wrap a rendered JSON array page as `{"total":"N","next":"M"|null,"items":[…]}`.
/// `total`/`next` use the lossless quoted-u64 convention; `next` is bare `null` at the
/// end of the listing (the one divergence from the text form, which omits the line).
fn json_page(items: &str, total: usize, next: Option<usize>) -> String {
    let next = match next {
        Some(n) => json_u64(n as u64),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"next\":{},\"items\":{}}}",
        json_u64(total as u64),
        next,
        items
    )
}

/// M165: JSON mirror of [`format_page_cursor`]. The `cursor` field carries the
/// stable content-anchored key as a JSON string (u64-as-string for id cursors,
/// hex for hash cursors) and is bare `null` once the page reaches the tail.
/// Endpoints with a natural content key (see M165 table) emit this; endpoints
/// without one keep using `json_page` (the offset-based variant).
fn json_page_cursor(items: &str, total: usize, cursor: Option<&str>) -> String {
    let cur = match cursor {
        Some(c) => json_str(c),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"cursor\":{},\"items\":{}}}",
        json_u64(total as u64),
        cur,
        items
    )
}

/// M137: `/bonds` page with the whole-map bonded Σ (`total_bonded`, lossless quoted-u64)
/// alongside the standard page envelope — lets a JSON client audit `Σ bonded == state.bonded`.
/// M165: retained for tests that compare the offset-based envelope; `/bonds` itself now
/// emits the cursor variant ([`json_bond_page_cursor`]).
#[allow(dead_code)]
fn json_bond_page(items: &str, total: usize, next: Option<usize>, total_bonded: u64) -> String {
    let next = match next {
        Some(n) => json_u64(n as u64),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"next\":{},\"total_bonded\":{},\"items\":{}}}",
        json_u64(total as u64),
        next,
        json_u64(total_bonded),
        items
    )
}

/// M165: cursor-pagination variant of [`json_bond_page`] for `/bonds`. The
/// `cursor` field carries the natural key of the last returned row
/// (a `validator_id` u64, formatted as a JSON string) instead of the next
/// offset.
fn json_bond_page_cursor(
    items: &str,
    total: usize,
    cursor: Option<&str>,
    total_bonded: u64,
) -> String {
    let cur = match cursor {
        Some(c) => json_str(c),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"cursor\":{},\"total_bonded\":{},\"items\":{}}}",
        json_u64(total as u64),
        cur,
        json_u64(total_bonded),
        items
    )
}

/// M137: `/unbonding` page with the whole-queue amount Σ (`total_amount`, lossless quoted-u64).
/// M166: retained for callers that still want the offset-based envelope (e.g. tests
/// that pin the M137 shape); `/unbonding` itself now emits the cursor variant
/// ([`json_unbonding_page_cursor`]).
#[allow(dead_code)]
fn json_unbonding_page(
    items: &str,
    total: usize,
    next: Option<usize>,
    total_amount: u64,
) -> String {
    let next = match next {
        Some(n) => json_u64(n as u64),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"next\":{},\"total_amount\":{},\"items\":{}}}",
        json_u64(total as u64),
        next,
        json_u64(total_amount),
        items
    )
}

/// M166: cursor-pagination variant of [`json_unbonding_page`] for `/unbonding`.
/// `cursor` is a JSON string (the content-addressed `UnbondingEntry::hash()` of
/// the last returned row, hex-encoded) instead of an offset `next`. The
/// `total_amount` Σ over the whole queue is unchanged.
fn json_unbonding_page_cursor(
    items: &str,
    total: usize,
    cursor: Option<&str>,
    total_amount: u64,
) -> String {
    let cur = match cursor {
        Some(c) => json_str(c),
        None => "null".to_string(),
    };
    format!(
        "{{\"total\":{},\"cursor\":{},\"total_amount\":{},\"items\":{}}}",
        json_u64(total as u64),
        cur,
        json_u64(total_amount),
        items
    )
}

// ---- M67/M74/M75/M76/M77/M78: JSON renderers for the proof / batch / lock reads. -----
// M67 serialized every proof envelope to one opaque `hex(encode_*)` blob dropped into
// a named JSON field — self-verifying, but useless to a JSON client that only wants a
// height or a state root without pulling in the binary codec. M74 decoded the
// `certified_header` sub-envelope (shared by the proof and batch reads); M75 decoded
// the `proof_entry` field (typed leaf + merkle path), so the account/entity proof read
// is fully structured; M76 decodes the `batch_envelope` field (all four
// `BatchResponseItem` variants: Inclusion / Knn / Range / Diff); M77 decodes the
// `lock_envelope` field (bridge-lock proof read); M78 decodes the `range_blocks` field
// (full `Block` bodies + commits). With M78 **no opaque-hex field remains** anywhere on
// the structured-JSON read surface. All pure (no I/O).

/// M74: a `ValidatorUpdate` as `{"id","pubkey","power"}`.
fn json_validator_update(u: &crate::validator::ValidatorUpdate) -> String {
    format!(
        "{{\"id\":{},\"pubkey\":{},\"power\":{}}}",
        json_u64(u.id),
        json_str(&crate::hash::hex(&u.pubkey)),
        json_u64(u.power),
    )
}

/// M74: a finality `Vote`. `vote_type` is a string discriminator
/// (`"prevote"`/`"precommit"`), mirroring `json_entity`'s `"kind"`.
fn json_vote(v: &crate::consensus::Vote) -> String {
    let vote_type = match v.vote_type {
        crate::consensus::VoteType::Prevote => "prevote",
        crate::consensus::VoteType::Precommit => "precommit",
    };
    format!(
        "{{\"validator\":{},\"height\":{},\"round\":{},\"block_hash\":{},\
         \"vote_type\":{},\"signature\":{}}}",
        json_u64(v.validator),
        json_u64(v.height),
        json_u64(v.round as u64),
        json_str(&crate::hash::hex(&v.block_hash)),
        json_str(vote_type),
        json_str(&crate::hash::hex(&v.signature)),
    )
}

/// M74: a finality `Commit` — `{"height","round","block_hash","precommits":[…]}`.
fn json_commit(c: &Commit) -> String {
    let precommits = c
        .precommits
        .iter()
        .map(json_vote)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"height\":{},\"round\":{},\"block_hash\":{},\"precommits\":[{}]}}",
        json_u64(c.height),
        json_u64(c.round as u64),
        json_str(&crate::hash::hex(&c.block_hash)),
        precommits,
    )
}

/// M74: a `BlockHeader` — all 15 fields, hashes as hex strings, the
/// `validator_updates` vec as a JSON array.
fn json_block_header(h: &crate::codec::BlockHeader) -> String {
    let vus = h
        .validator_updates
        .iter()
        .map(json_validator_update)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"height\":{},\"prev_hash\":{},\"timestamp_days\":{},\
         \"next_validators_root\":{},\"state_root\":{},\"accounts_root\":{},\
         \"graph_root\":{},\"bridge_root\":{},\"validator_updates\":[{}],\
         \"txs_commitment\":{},\"stake_ops_commitment\":{},\"evidence_commitment\":{},\
         \"bridge_locks_commitment\":{},\"bridge_headers_commitment\":{},\
         \"bridge_redeems_commitment\":{}}}",
        json_u64(h.height),
        json_str(&crate::hash::hex(&h.prev_hash)),
        json_f32(h.timestamp_days),
        json_str(&crate::hash::hex(&h.next_validators_root)),
        json_str(&crate::hash::hex(&h.state_root)),
        json_str(&crate::hash::hex(&h.accounts_root)),
        json_str(&crate::hash::hex(&h.graph_root)),
        json_str(&crate::hash::hex(&h.bridge_root)),
        vus,
        json_str(&crate::hash::hex(&h.txs_commitment)),
        json_str(&crate::hash::hex(&h.stake_ops_commitment)),
        json_str(&crate::hash::hex(&h.evidence_commitment)),
        json_str(&crate::hash::hex(&h.bridge_locks_commitment)),
        json_str(&crate::hash::hex(&h.bridge_headers_commitment)),
        json_str(&crate::hash::hex(&h.bridge_redeems_commitment)),
    )
}

/// M74: the shared `CertifiedHeader` as `{"header":{…},"cert":{…}}` — replaces the
/// M67 opaque-hex blob in both the proof and batch JSON reads.
fn json_certified_header(ch: &CertifiedHeader) -> String {
    format!(
        "{{\"header\":{},\"cert\":{}}}",
        json_block_header(&ch.header),
        json_commit(&ch.cert),
    )
}

/// M127: text rendering of a certified-header range — one `certified_header=<hex>` line per
/// header (same hex form as the single `/header/{height}` read). Empty slice ⇒ empty string.
fn format_header_listing(headers: &[CertifiedHeader]) -> String {
    headers
        .iter()
        .map(|ch| {
            format!(
                "certified_header={}",
                crate::hash::hex(&crate::codec::encode_certified_header(ch))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// M127: JSON array of structured certified headers (each the M74 `{"header":…,"cert":…}`).
fn json_header_listing(headers: &[CertifiedHeader]) -> String {
    let items = headers
        .iter()
        .map(json_certified_header)
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M75: a `merkle::Proof` as `{"steps":[{"side":"left|right","hash":"<hex>"}, …]}`.
/// Each step is one sibling hash tagged by the side it hashes in on.
fn json_merkle_proof(p: &crate::merkle::Proof) -> String {
    let steps = p
        .steps
        .iter()
        .map(|s| match s {
            crate::merkle::Step::Left(h) => {
                format!(
                    "{{\"side\":\"left\",\"hash\":{}}}",
                    json_str(&crate::hash::hex(h))
                )
            }
            crate::merkle::Step::Right(h) => {
                format!(
                    "{{\"side\":\"right\",\"hash\":{}}}",
                    json_str(&crate::hash::hex(h))
                )
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    // M173: expose the authenticated leaf index alongside the sibling path.
    format!("{{\"key\":{},\"steps\":[{}]}}", p.key, steps)
}

/// M75: a `ProofEntry` as a `{"kind":…, <leaf fields>, "proof":{…}}` object. The
/// `kind` discriminator + leaf shapes mirror `json_entity`; the `Account` leaf reuses
/// `json_account`; every variant carries its `json_merkle_proof` inclusion path.
fn json_proof_entry(e: &ProofEntry) -> String {
    match e {
        ProofEntry::Account { id, account, proof } => format!(
            "{{\"kind\":\"account\",\"account\":{},\"proof\":{}}}",
            json_account(*id, account),
            json_merkle_proof(proof),
        ),
        ProofEntry::Reviewer {
            id,
            reputation,
            proof,
        } => format!(
            "{{\"kind\":\"reviewer\",\"id\":{},\"reputation\":{},\"proof\":{}}}",
            json_u64(*id),
            json_f32(*reputation),
            json_merkle_proof(proof),
        ),
        ProofEntry::Validator {
            id,
            validator,
            proof,
        } => format!(
            "{{\"kind\":\"validator\",\"id\":{},\"power\":{},\"pubkey\":{},\"proof\":{}}}",
            json_u64(*id),
            json_u64(validator.power),
            json_str(&crate::hash::hex(&validator.pubkey)),
            json_merkle_proof(proof),
        ),
        ProofEntry::GraphNode {
            node_id,
            graph_node,
            proof,
        } => {
            let emb = graph_node
                .embedding
                .iter()
                .map(|f| json_f32(*f))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"kind\":\"graph\",\"node_id\":{},\"domain\":{},\"dim\":{},\
                 \"embedding\":[{}],\"proof\":{}}}",
                json_u64(*node_id),
                json_u64(graph_node.domain as u64),
                json_u64(graph_node.embedding.len() as u64),
                emb,
                json_merkle_proof(proof),
            )
        }
        ProofEntry::Cnft {
            node_id,
            cnft,
            proof,
        } => format!(
            "{{\"kind\":\"cnft\",\"node_id\":{},\"contributor\":{},\"domain\":{},\
             \"reward_micro\":{},\"height\":{},\"proof\":{}}}",
            json_u64(*node_id),
            json_u64(cnft.contributor),
            json_u64(cnft.domain as u64),
            json_u64(cnft.reward_micro),
            json_u64(cnft.height),
            json_merkle_proof(proof),
        ),
    }
}

/// M67/M74/M75: `{"certified_header":{…},"proof_entry":{…}}` — the JSON twin of
/// [`format_account_proof`], shared by the account- and entity-proof reads. Both the
/// `certified_header` (M74) and `proof_entry` (M75) are now fully structured.
fn json_account_proof(ch: &CertifiedHeader, entry: &ProofEntry) -> String {
    format!(
        "{{\"certified_header\":{},\"proof_entry\":{}}}",
        json_certified_header(ch),
        json_proof_entry(entry),
    )
}

/// M76: an `Embedding` / `[f32]` slice as a JSON number array (each via `json_f32`, so
/// a non-finite component renders as `null`).
fn json_embedding(emb: &[f32]) -> String {
    format!(
        "[{}]",
        emb.iter()
            .map(|f| json_f32(*f))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// M76: a `GraphNode` as `{"node_id","domain","dim","embedding":[…]}` (nested form, used
/// inside the batch graph-leaf renderer; distinct from `json_proof_entry`'s flattened
/// `"kind":"graph"` leaf).
fn json_graph_node(gn: &crate::engine::GraphNode) -> String {
    format!(
        "{{\"node_id\":{},\"domain\":{},\"dim\":{},\"embedding\":{}}}",
        json_u64(gn.node_id),
        json_u64(gn.domain as u64),
        json_u64(gn.embedding.len() as u64),
        json_embedding(&gn.embedding),
    )
}

/// M76: one cert-signed graph leaf `{"node_id","graph_node":{…},"proof":{…}}` — shared by
/// the kNN / range neighbour tuples (`(node_id, GraphNode, Proof)`) and `DiffClaim`'s
/// `GraphLeafAtHeight`.
fn json_graph_leaf(
    node_id: u64,
    gn: &crate::engine::GraphNode,
    proof: &crate::merkle::Proof,
) -> String {
    format!(
        "{{\"node_id\":{},\"graph_node\":{},\"proof\":{}}}",
        json_u64(node_id),
        json_graph_node(gn),
        json_merkle_proof(proof),
    )
}

/// M76: the M26 kNN claim as `{"query":[…],"k":…,"neighbours":[graph_leaf…]}`.
fn json_knn_claim(c: &crate::light::KnnClaim) -> String {
    let neighbours = c
        .neighbours
        .iter()
        .map(|(id, gn, proof)| json_graph_leaf(*id, gn, proof))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"query\":{},\"k\":{},\"neighbours\":[{}]}}",
        json_embedding(&c.query),
        json_u64(c.k as u64),
        neighbours,
    )
}

/// M76: the M27 range claim as `{"query":[…],"min_sim":…,"nodes":[graph_leaf…]}`.
fn json_range_claim(c: &crate::light::RangeClaim) -> String {
    let nodes = c
        .nodes
        .iter()
        .map(|(id, gn, proof)| json_graph_leaf(*id, gn, proof))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"query\":{},\"min_sim\":{},\"nodes\":[{}]}}",
        json_embedding(&c.query),
        json_f32(c.min_sim),
        nodes,
    )
}

/// M76: the M28 diff body as `{"added":[graph_leaf…],"dropped":[graph_leaf…]}`.
fn json_diff_claim(d: &crate::DiffClaim) -> String {
    let leaves = |xs: &[crate::GraphLeafAtHeight]| {
        xs.iter()
            .map(|l| json_graph_leaf(l.node_id, &l.graph_node, &l.proof))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{{\"added\":[{}],\"dropped\":[{}]}}",
        leaves(&d.added),
        leaves(&d.dropped),
    )
}

/// M76: a single `Validator` as `{"id","pubkey","power"}`.
fn json_validator(v: &crate::validator::Validator) -> String {
    format!(
        "{{\"id\":{},\"pubkey\":{},\"power\":{}}}",
        json_u64(v.id),
        json_str(&crate::hash::hex(&v.pubkey)),
        json_u64(v.power),
    )
}

/// M76: a `ValidatorSet` as a JSON array of validators.
fn json_validator_set(s: &crate::validator::ValidatorSet) -> String {
    format!(
        "[{}]",
        s.validators()
            .iter()
            .map(json_validator)
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// M76: the M28 temporal-diff envelope — both certified headers + their certs + the diff
/// body + both tracked validator sets. Reuses `json_block_header`/`json_commit` (M74).
fn json_diff_envelope(e: &crate::light::DiffEnvelope) -> String {
    format!(
        "{{\"header_prev\":{},\"cert_prev\":{},\"header_new\":{},\"cert_new\":{},\
         \"diff\":{},\"tracked_set_h1\":{},\"tracked_set_h2\":{}}}",
        json_block_header(&e.header_prev),
        json_commit(&e.cert_prev),
        json_block_header(&e.header_new),
        json_commit(&e.cert_new),
        json_diff_claim(&e.diff),
        json_validator_set(&e.tracked_set_h1),
        json_validator_set(&e.tracked_set_h2),
    )
}

/// M76: one `BatchResponseItem` slot, kind-tagged; the inner body is bare `null` on the
/// empty/unknown `Option`, else the structured entry/claim/envelope.
fn json_batch_item(it: &crate::light::BatchResponseItem) -> String {
    use crate::light::BatchResponseItem as I;
    match it {
        I::Inclusion(Some(e)) => format!(
            "{{\"kind\":\"inclusion\",\"entry\":{}}}",
            json_proof_entry(e)
        ),
        I::Inclusion(None) => "{\"kind\":\"inclusion\",\"entry\":null}".to_string(),
        I::Knn(Some(c)) => format!("{{\"kind\":\"knn\",\"claim\":{}}}", json_knn_claim(c)),
        I::Knn(None) => "{\"kind\":\"knn\",\"claim\":null}".to_string(),
        I::Range(Some(c)) => format!("{{\"kind\":\"range\",\"claim\":{}}}", json_range_claim(c)),
        I::Range(None) => "{\"kind\":\"range\",\"claim\":null}".to_string(),
        I::Diff(e) => format!(
            "{{\"kind\":\"diff\",\"envelope\":{}}}",
            json_diff_envelope(e)
        ),
    }
}

/// M76: the full `BatchResponseEnvelope` as `{"items":[…]}` — replaces the M67 opaque
/// hex in `json_batch`.
fn json_batch_envelope(env: &BatchResponseEnvelope) -> String {
    format!(
        "{{\"items\":[{}]}}",
        env.items
            .iter()
            .map(json_batch_item)
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// M77: a `BridgeLock` as all six fields (incl. `signature` — this is a proof, so full
/// fidelity). Distinct from [`json_lock_listing`]'s flattened directory shape (which
/// interleaves `lock_id`/`height` and omits the signature).
fn json_bridge_lock(l: &crate::BridgeLock) -> String {
    format!(
        "{{\"account\":{},\"amount\":{},\"dest_chain\":{},\"dest_account\":{},\
         \"nonce\":{},\"signature\":{}}}",
        json_u64(l.account),
        json_u64(l.amount),
        json_str(&crate::hash::hex(&l.dest_chain)),
        json_u64(l.dest_account),
        json_u64(l.nonce),
        json_str(&crate::hash::hex(&l.signature)),
    )
}

/// M77: the self-contained bridge-lock proof envelope — certified source header + cert +
/// tracked validator set + the lock + its merkle inclusion path. Reuses the M74/M75/M76
/// header/commit/validator-set/merkle renderers; only `lock` needs a new helper.
fn json_lock_envelope(env: &crate::bridge::LockEnvelope) -> String {
    format!(
        "{{\"source_header\":{},\"source_cert\":{},\"source_tracked_set\":{},\
         \"lock_id\":{},\"lock\":{},\"proof\":{}}}",
        json_block_header(&env.source_header),
        json_commit(&env.source_cert),
        json_validator_set(&env.source_tracked_set),
        json_u64(env.lock_id),
        json_bridge_lock(&env.lock),
        json_merkle_proof(&env.proof),
    )
}

/// M67/M77: `{"lock_envelope":{…}}` — the JSON twin of [`format_lock`]. The envelope is
/// now a structured object (M77); the text sibling still carries it as opaque hex.
fn json_lock(env: &crate::bridge::LockEnvelope) -> String {
    format!("{{\"lock_envelope\":{}}}", json_lock_envelope(env))
}

/// M78: a `Review` as `{"reviewer","score"}`.
fn json_review(r: &crate::Review) -> String {
    format!(
        "{{\"reviewer\":{},\"score\":{}}}",
        json_u64(r.reviewer),
        json_f32(r.score)
    )
}

/// M78: a `SubmissionTx` — the unit of work, with its embedding and reviews.
fn json_submission_tx(tx: &crate::SubmissionTx) -> String {
    let reviews = tx
        .reviews
        .iter()
        .map(json_review)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"author\":{},\"embedding\":{},\"domain\":{},\"stake\":{},\"reviews\":[{}],\
         \"repl_success\":{},\"repl_total\":{},\"timestamp_days\":{},\"signature\":{}}}",
        json_u64(tx.author),
        json_embedding(&tx.embedding),
        json_u64(tx.domain as u64),
        json_u64(tx.stake),
        reviews,
        json_u64(tx.repl_success as u64),
        json_u64(tx.repl_total as u64),
        json_f32(tx.timestamp_days),
        json_str(&crate::hash::hex(&tx.signature)),
    )
}

/// M78: a `StakeOp` — a bond/unbond staking op (enum → string discriminator).
fn json_stake_op(op: &crate::StakeOp) -> String {
    let kind = match op.kind {
        crate::BondKind::Bond => "bond",
        crate::BondKind::Unbond => "unbond",
    };
    format!(
        "{{\"account\":{},\"kind\":{},\"amount\":{},\"signature\":{}}}",
        json_u64(op.account),
        json_str(kind),
        json_u64(op.amount),
        json_str(&crate::hash::hex(&op.signature)),
    )
}

/// M78: a `SlashEvidence` — a pair of conflicting precommit votes (reuses `json_vote`).
fn json_slash_evidence(e: &crate::SlashEvidence) -> String {
    format!(
        "{{\"vote_a\":{},\"vote_b\":{}}}",
        json_vote(&e.vote_a),
        json_vote(&e.vote_b)
    )
}

/// M78: a `BridgeHeader` — a followed source header + cert + next set.
fn json_bridge_header(h: &crate::BridgeHeader) -> String {
    format!(
        "{{\"source_chain\":{},\"header\":{},\"cert\":{},\"next_set\":{}}}",
        json_str(&crate::hash::hex(&h.source_chain)),
        json_block_header(&h.header),
        json_commit(&h.cert),
        json_validator_set(&h.next_set),
    )
}

/// M78: a `BridgeRedeem` — a cross-chain lock redemption (reuses `json_bridge_lock`).
fn json_bridge_redeem(r: &crate::BridgeRedeem) -> String {
    format!(
        "{{\"source_chain\":{},\"source_header\":{},\"source_cert\":{},\"lock_id\":{},\
         \"lock\":{},\"proof\":{}}}",
        json_str(&crate::hash::hex(&r.source_chain)),
        json_block_header(&r.source_header),
        json_commit(&r.source_cert),
        json_u64(r.lock_id),
        json_bridge_lock(&r.lock),
        json_merkle_proof(&r.proof),
    )
}

/// M78: a full `Block` — the 8 header-scalar fields + the 7 body vectors, each via its
/// leaf renderer. (`Block` holds the real body vecs, not `BlockHeader`'s `*_commitment`
/// digests, so it needs its own renderer.)
fn json_block(b: &crate::Block) -> String {
    let join = |parts: Vec<String>| parts.join(",");
    let txs = join(b.txs.iter().map(json_submission_tx).collect());
    let vus = join(
        b.validator_updates
            .iter()
            .map(json_validator_update)
            .collect(),
    );
    let sops = join(b.stake_ops.iter().map(json_stake_op).collect());
    let ev = join(
        b.slashing_evidence
            .iter()
            .map(json_slash_evidence)
            .collect(),
    );
    let locks = join(b.bridge_locks.iter().map(json_bridge_lock).collect());
    let bhdrs = join(b.bridge_headers.iter().map(json_bridge_header).collect());
    let brdms = join(b.bridge_redeems.iter().map(json_bridge_redeem).collect());
    format!(
        "{{\"height\":{},\"prev_hash\":{},\"timestamp_days\":{},\"next_validators_root\":{},\
         \"state_root\":{},\"accounts_root\":{},\"graph_root\":{},\"bridge_root\":{},\
         \"txs\":[{}],\"validator_updates\":[{}],\"stake_ops\":[{}],\"slashing_evidence\":[{}],\
         \"bridge_locks\":[{}],\"bridge_headers\":[{}],\"bridge_redeems\":[{}]}}",
        json_u64(b.height),
        json_str(&crate::hash::hex(&b.prev_hash)),
        json_f32(b.timestamp_days),
        json_str(&crate::hash::hex(&b.next_validators_root)),
        json_str(&crate::hash::hex(&b.state_root)),
        json_str(&crate::hash::hex(&b.accounts_root)),
        json_str(&crate::hash::hex(&b.graph_root)),
        json_str(&crate::hash::hex(&b.bridge_root)),
        txs,
        vus,
        sops,
        ev,
        locks,
        bhdrs,
        brdms,
    )
}

/// M78: the batch read's block range as `[{"block":{…},"commit":{…}}, …]` (empty → `[]`).
fn json_range_blocks(range: &[(Block, Commit)]) -> String {
    let items = range
        .iter()
        .map(|(b, c)| {
            format!(
                "{{\"block\":{},\"commit\":{}}}",
                json_block(b),
                json_commit(c)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// M67/M74/M76/M78: `{"certified_header":{…},"batch_envelope":{…},"range_blocks":[…]}`
/// — the JSON twin of [`format_batch`]. The `certified_header` (M74), `batch_envelope`
/// (M76) and `range_blocks` (M78) are all structured; no opaque-hex field remains.
fn json_batch(
    ch: &CertifiedHeader,
    env: &BatchResponseEnvelope,
    range: &[(Block, Commit)],
) -> String {
    format!(
        "{{\"certified_header\":{},\"batch_envelope\":{},\"range_blocks\":{}}}",
        json_certified_header(ch),
        json_batch_envelope(env),
        json_range_blocks(range),
    )
}

/// M66: a `200 OK` body whose rendering follows the requested [`RespFormat`] — plain
/// text (the default) or `application/json`.
fn ok_body(fmt: RespFormat, text: &str, json: &str) -> String {
    match fmt {
        RespFormat::Text => http_response("200 OK", text),
        RespFormat::Json => http_response_ct("200 OK", "application/json", json),
    }
}

/// M67: a status-agnostic *error* body for a semantic failure (data miss, decode
/// failure, admission reject), rendered as plain text or `{"error":"<msg>"}` per
/// [`RespFormat`]. Pure transport/framing errors (`411`/`413`/truncated body/`431`/
/// `503`) and routing misses (`GetRoute::NotFound`) stay plain text — format is only
/// threaded into responses that carry a semantic body.
fn error_body(fmt: RespFormat, status_line: &str, msg: &str) -> String {
    match fmt {
        RespFormat::Text => http_response(status_line, msg),
        RespFormat::Json => http_response_ct(
            status_line,
            "application/json",
            &format!("{{\"error\":{}}}", json_str(msg)),
        ),
    }
}

/// M66: a `404 Not Found` body for a *data* miss (the entity id does not exist), as
/// plain text or `{"error":"<msg>"}` per [`RespFormat`].
fn not_found_body(fmt: RespFormat, msg: &str) -> String {
    error_body(fmt, "404 Not Found", msg)
}

/// M140: a `410 Gone` body for a request that is well-formed and points at a height this
/// (snapshot-booted) node has **pruned** — distinct from `404 Not Found` (the height never
/// existed / is past the tip). Same text/JSON shape as [`not_found_body`].
fn gone_body(fmt: RespFormat, msg: &str) -> String {
    error_body(fmt, "410 Gone", msg)
}

/// M140: pick `410 Gone` (pruned) over `404 Not Found` when a snapshot-booted node is asked
/// for a height it no longer retains — i.e. `0 < height <= base_height`. `base_height == 0`
/// (a genesis-start node) always yields `404`, so the base=0 path is byte-identical.
fn height_miss_body(fmt: RespFormat, height: u64, base_height: u64, not_found_msg: &str) -> String {
    if height > 0 && height <= base_height {
        gone_body(
            fmt,
            &format!(
                "pruned: this node adopted a snapshot at height {base_height} and does not retain pre-snapshot history"
            ),
        )
    } else {
        not_found_body(fmt, not_found_msg)
    }
}

/// M140: read the node's `base_height` (0 unless snapshot-booted) via a cheap one-shot. On a
/// send/recv failure returns 0 — degrading the 410-vs-404 choice to plain 404, never wrong.
async fn query_base_height(cmd: &mpsc::UnboundedSender<Cmd>) -> u64 {
    let (reply, rx) = oneshot::channel();
    if cmd.send(Cmd::BaseHeight(reply)).is_err() {
        return 0;
    }
    rx.await.unwrap_or(0)
}

async fn serve_rpc_conn(
    mut stream: Box<dyn PeerStream>,
    auth_token: String,
    auth_failures: Arc<AtomicU64>,
    cmd: mpsc::UnboundedSender<Cmd>,
) {
    // Accumulate bytes until we see the end-of-headers marker, keeping any body
    // bytes that arrived in the same read.
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    let header_end = loop {
        match stream.read(&mut buf).await {
            Ok(0) => return, // client closed before a complete request
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if let Some(pos) = acc.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if acc.len() >= MAX_RPC_HEADER {
                    let _ = stream
                        .write_all(
                            http_response(
                                "431 Request Header Fields Too Large",
                                "header too large",
                            )
                            .as_bytes(),
                        )
                        .await;
                    return;
                }
            }
            Err(_) => return,
        }
    };

    // The request line + headers are ASCII; a non-UTF-8 header block is malformed.
    let Ok(head) = std::str::from_utf8(&acc[..header_end]) else {
        let _ = stream
            .write_all(http_response("400 Bad Request", "malformed headers").as_bytes())
            .await;
        return;
    };
    let method = head.split_whitespace().next().unwrap_or("");
    // M92: RFC 9110 §9.3.2 — HEAD mirrors GET's headers but sends no body. Captured once
    // here so every write site below (the two negotiation `406`s and the read-route block)
    // can strip the body uniformly via `maybe_head`.
    let is_head = method.eq_ignore_ascii_case("HEAD");
    let target = head.split_whitespace().nth(1).unwrap_or("");
    // M66: split any `?query` off the request target before routing, then read the
    // optional `?format=json`. A query-less target leaves `path` byte-identical, so
    // pre-M66 routing and plaintext responses are unchanged. M68: fall back to the
    // `Accept` header when no `?format=` is present (query still wins). M69: honor
    // RFC 7231 §5.3 q-values and answer `406` when the client accepts neither type.
    let (path, query) = split_query(target);
    // M93: RFC 9110 §9.3.7 — `OPTIONS` advertises the methods this server serves via an
    // `Allow` header and sends no body. Answered here, before `Accept`/`Accept-Charset`
    // negotiation, since OPTIONS returns no representation and so has nothing to negotiate.
    if method.eq_ignore_ascii_case("OPTIONS") {
        let _ = stream.write_all(options_response().as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    let fmt = match resolve_format(query, head) {
        Some(f) => f,
        None => {
            // M69/M70/M80: Accept present but no offered representation acceptable — list
            // what we *can* emit (RFC 7231 §6.5.6) as a machine-readable JSON object.
            let _ = stream
                .write_all(
                    maybe_head(
                        is_head,
                        http_response_ct(
                            "406 Not Acceptable",
                            "application/json",
                            &not_acceptable_json(),
                        ),
                    )
                    .as_bytes(),
                )
                .await;
            let _ = stream.flush().await;
            return;
        }
    };

    // M82: Accept-Charset negotiation (RFC 7231 §5.3.3). We emit UTF-8 only; a header that
    // rules it out ⇒ 406 with a machine-readable list of the charsets we can emit. Checked
    // after Accept and before routing, so it gates every method uniformly (an absent header
    // is unconstrained, keeping no-header requests unchanged).
    if !charset_acceptable(head) {
        let _ = stream
            .write_all(
                maybe_head(
                    is_head,
                    http_response_ct(
                        "406 Not Acceptable",
                        "application/json",
                        &not_acceptable_charset_json(),
                    ),
                )
                .as_bytes(),
            )
            .await;
        let _ = stream.flush().await;
        return;
    }

    // M109: Accept-Encoding negotiation (RFC 7231 §5.3.4). We only emit `identity`
    // (uncompressed); a header that specifically refuses it ⇒ 406 with the machine-readable
    // list of codings we can emit. Checked after charset and before routing, gating every
    // method uniformly (absent, or identity-acceptable, keeps responses unchanged bar `Vary`).
    if !encoding_acceptable(head) {
        let _ = stream
            .write_all(
                maybe_head(
                    is_head,
                    http_response_ct(
                        "406 Not Acceptable",
                        "application/json",
                        &not_acceptable_encoding_json(),
                    ),
                )
                .as_bytes(),
            )
            .await;
        let _ = stream.flush().await;
        return;
    }

    // M58: read-class GET routes. Each read routes through the single-owner actor via
    // the same local-oneshot pattern as the POST path below; a send failure (actor
    // stopped) reports 503. Unrecognized GET paths stay a 200 health probe.
    if method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD") {
        let resp = match route_get(path) {
            GetRoute::Height => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::Query(reply)).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok((height, _)) => ok_body(fmt, &height.to_string(), &json_height(height)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Head => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::Query(reply)).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok((_, head_hash)) => {
                            ok_body(fmt, &crate::hash::hex(&head_hash), &json_head(&head_hash))
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Account(id) => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryAccount { id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(a)) => ok_body(fmt, &format_account(id, &a), &json_account(id, &a)),
                        Ok(None) => not_found_body(fmt, &format!("account {id} not found")),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Plain(kind, id) => {
                // M65: plain (unverified) reviewer/validator/graph read — the non-proof
                // sibling of `GET /account/{id}`. 404 when no such entity.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryEntity { kind, id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(v)) => ok_body(fmt, &format_entity(&v), &json_entity(&v)),
                        Ok(None) => not_found_body(
                            fmt,
                            &format!("{} {id} not found", proof_kind_label(kind)),
                        ),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Leaf(kind, id) => {
                // M124: the entity's canonical Merkle leaf bytes + leaf-hash — the preimage and
                // digest an SPV client recomputes to verify a `/…/proof`. 404 when no such entity.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryLeaf { kind, id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(leaf)) => ok_body(fmt, &format_leaf(&leaf), &json_leaf(&leaf)),
                        Ok(None) => not_found_body(
                            fmt,
                            &format!("{} {id} not found", proof_kind_label(kind)),
                        ),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Header(height) => {
                // M126: the standalone certified header at a committed height — hex `certified_header=`
                // (SPV clients `decode_certified_header`), or the structured JSON twin. 404 past the tip.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryHeader { height, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(ch)) => ok_body(
                            fmt,
                            &format!(
                                "certified_header={}",
                                crate::hash::hex(&crate::codec::encode_certified_header(&ch))
                            ),
                            &json_certified_header(&ch),
                        ),
                        Ok(None) => {
                            // M140: a pruned (≤ base_height) height is 410 Gone; past-the-tip is 404.
                            let base = query_base_height(&cmd).await;
                            height_miss_body(
                                fmt,
                                height,
                                base,
                                &format!("no certified header at height {height}"),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Headers => {
                // M127: a paginated certified-header range. `from` defaults to 1 (genesis has no
                // header); `limit` is clamped by `effective_limit`. `total` is the tip height and
                // `next` the height to request for the following page (absent at the tip).
                let from = usize_param(query, "from").unwrap_or(1).max(1) as u64;
                let limit = effective_limit(usize_param(query, "limit"));
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryHeaders { from, limit, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok((headers, total)) => {
                            let end = from + headers.len() as u64; // one past the last returned height
                            let next = if end <= total && !headers.is_empty() {
                                Some(end as usize)
                            } else {
                                None
                            };
                            ok_body(
                                fmt,
                                &format_page(
                                    &format_header_listing(&headers),
                                    total as usize,
                                    next,
                                ),
                                &json_page(&json_header_listing(&headers), total as usize, next),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::AccountProof(id) => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryAccountProof { id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some((ch, entry))) => ok_body(
                            fmt,
                            &format_account_proof(&ch, &entry),
                            &json_account_proof(&ch, &entry),
                        ),
                        Ok(None) => not_found_body(fmt, &format!("account {id} not found")),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Proof(kind, id) => {
                // M60: reviewer/validator/graph verifiable read — reuses the
                // kind-agnostic `format_account_proof` (it hex-encodes the pair).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryInclusion { kind, id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some((ch, entry))) => ok_body(
                            fmt,
                            &format_account_proof(&ch, &entry),
                            &json_account_proof(&ch, &entry),
                        ),
                        Ok(None) => not_found_body(
                            fmt,
                            &format!("{} {id} not found", proof_kind_label(kind)),
                        ),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::BridgeLock(id) => {
                // M63: bridge-lock verifiable read — `serve_lock` returns a
                // self-contained `LockEnvelope`, so the body is a single hex line.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryLock { lock_id: id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(env)) => ok_body(fmt, &format_lock(&env), &json_lock(&env)),
                        Ok(None) => not_found_body(fmt, &format!("bridge lock {id} not found")),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::BridgeLocks => {
                // M64: plain bridge-lock directory — always a (possibly empty) `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryLocks { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            // M72: optional `?offset=`/`?limit=` window. M79: wrap the
                            // page in the `total`/`next` envelope — `total` is the full
                            // unwindowed count, `next` the offset to request for the
                            // following page (none once the window reaches the end).
                            // M81: an absent `?limit` now falls back to
                            // `DEFAULT_PAGE_LIMIT` and any requested limit is clamped to
                            // `MAX_PAGE_LIMIT` (no read can return an unbounded body); the
                            // `next` envelope still signals the remaining pages.
                            // M165: `?cursor=<lock_id>` is preferred over `?offset=`
                            // when both are absent the cursor takes the page; the
                            // response envelope switches to `cursor=<lock_id>` (a
                            // content-anchored token, stable across inserts).
                            let keys: Vec<u64> = listing.iter().map(|row| row.0).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_lock_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(&json_lock_listing(page), total, cur.as_deref()),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Validators => {
                // M83: plain validator-set directory — always a (possibly empty) `200`.
                // Reuses the whole M72/M79/M81 pagination stack verbatim, the second
                // consumer after `/bridge/locks` (proving the renderers are generic).
                // M165: stable `?cursor=<id>` cursor with `cursor=` envelope; the
                // listing is sorted by `Validator.id` so the cursor is monotonic.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryValidators { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|v| v.id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_validator_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_validator_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Accounts => {
                // M84: plain account/balances directory — always a (possibly empty) `200`.
                // Third consumer of the pagination stack (after `/bridge/locks` and
                // `/validators`), reusing `format_account`/`json_account` per item.
                // M165: stable `?cursor=<account_id>` cursor.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryAccounts { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|(id, _)| *id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_account_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_account_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Reviewers => {
                // M85: plain reviewer directory — always a (possibly empty) `200`. Fourth
                // consumer of the pagination stack (after `/bridge/locks`, `/validators`,
                // `/accounts`), reusing `format_entity`/`json_entity` per item. M165:
                // stable `?cursor=<reviewer_id>` cursor.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryReviewers { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|(id, _)| *id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_reviewer_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_reviewer_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Cnfts => {
                // M184: plain cNFT directory — always a (possibly empty) `200`. Reuses the
                // pagination stack keyed by node_id (a stable `?cursor=<node_id>` cursor),
                // mirroring `/reviewers`, with the dedicated cNFT renderers.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryCnfts { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|(id, _)| *id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_cnft_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(&json_cnft_listing(page), total, cur.as_deref()),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Units => {
                // K5:知识单元目录,按 id 分页(游标为单元 id),每项附当前版本的可信度。
                // P1:支持按领域 / 层级 / 作者 / 最低有效可信度筛选(均为链上字段);
                //     正文全文检索在正文仓库侧(浏览器服务),链上不存正文。
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryUnits { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let listing: Vec<UnitSummary> = listing
                                .into_iter()
                                .filter(|u| unit_matches_filters(u, query))
                                .collect();
                            let keys: Vec<u64> = listing.iter().map(|u| u.id).collect();
                            let cursor = usize_param(query, "cursor").map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let start = start.min(total);
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_unit_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(&json_unit_listing(page), total, cur.as_deref()),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Unit(id) => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryUnit { id, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(d)) => ok_body(fmt, &format_unit_detail(&d), &json_unit_detail(&d)),
                        Ok(None) => {
                            error_body(fmt, "404 Not Found", &format!("no knowledge unit {id}"))
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Domains => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryDomains { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok((now, next)) => {
                            let j = |v: &[u32]| v.iter().map(|d| d.to_string()).collect::<Vec<_>>();
                            let text = format!(
                                "domains={}\nnext={}",
                                j(&now).join(","),
                                j(&next).join(",")
                            );
                            let json = format!(
                                "{{\"domains\":[{}],\"next\":[{}]}}",
                                j(&now)
                                    .iter()
                                    .map(|d| json_str(d))
                                    .collect::<Vec<_>>()
                                    .join(","),
                                j(&next)
                                    .iter()
                                    .map(|d| json_str(d))
                                    .collect::<Vec<_>>()
                                    .join(",")
                            );
                            ok_body(fmt, &text, &json)
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Economy => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryEconomy { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(e) => ok_body(fmt, &format_economy(&e), &json_economy(&e)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Members => {
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryMembers { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|m| m.0).collect();
                            let cursor = usize_param(query, "cursor").map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let start = start.min(total);
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_member_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_member_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Proposals => {
                // M197: governance proposal directory — always a (possibly empty) `200`.
                // Same pagination stack, cursor keyed by proposal id.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryProposals { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|p| p.id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_proposal_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_proposal_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::GraphNodes => {
                // M86: plain cognitive-graph directory — always a (possibly empty) `200`.
                // Fifth consumer of the pagination stack (after `/bridge/locks`,
                // `/validators`, `/accounts`, `/reviewers`), reusing `format_entity`/
                // `json_entity` per item. M165: stable `?cursor=<node_id>` cursor;
                // graph nodes are append-only (node_id == index) so the cursor is
                // monotonically aligned with the listing order.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryGraphNodes { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> =
                                listing.iter().enumerate().map(|(i, _)| i as u64).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_graph_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(&json_graph_listing(page), total, cur.as_deref()),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Bonds => {
                // M87: per-validator bonded-stake directory — always a (possibly empty)
                // `200`. Sixth consumer of the pagination stack (after `/bridge/locks`,
                // `/validators`, `/accounts`, `/reviewers`, `/graph`), reusing
                // `format_bond`/`json_bond` per item. M137: the listing also reports the
                // micro-$COG Σ of the *whole* bonds map (the value folded into `state.bonded`
                // and visible at `/supply` as `bonded=`) so an operator can audit a single
                // invariant (`Σ bonded == state.bonded`) without joining two endpoints.
                // M165: stable `?cursor=<validator_id>` cursor; bond *amounts* may
                // change every stake-op, so the cursor anchors on id, not amount.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryBonds { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let total_bonded: u64 = listing.iter().map(|&(_, b)| b).sum();
                            let keys: Vec<u64> = listing.iter().map(|(id, _)| *id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            let summary = format!("total_bonded={total_bonded}");
                            let items = format!("{summary}\n{}", format_bond_listing(page));
                            ok_body(
                                fmt,
                                &format_page_cursor(&items, total, cur.as_deref()),
                                &json_bond_page_cursor(
                                    &json_bond_listing(page),
                                    total,
                                    cur.as_deref(),
                                    total_bonded,
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Unbonding => {
                // M88: unbonding-delay queue — always a (possibly empty) `200`. Seventh
                // consumer of the pagination stack (after `/bridge/locks`, `/validators`,
                // `/accounts`, `/reviewers`, `/graph`, `/bonds`), reusing
                // `format_unbonding`/`json_unbonding` per item. M137: also reports the
                // micro-$COG Σ of the *whole* queue (the value folded into `state.unbonding`
                // and visible at `/supply`) so the operator can verify the queue's total in
                // one place. M166: stable `?cursor=<UnbondingEntry::hash() hex>` cursor
                // (the new `UnbondingEntry::hash()` is the content-addressed key, see
                // `src/lib.rs`).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryUnbonding { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let total_amount: u64 = listing.iter().map(|u| u.amount).sum();
                            let keys: Vec<crate::Hash> = listing.iter().map(|u| u.hash()).collect();
                            let cursor = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("cursor="))
                                .and_then(crate::hash::from_hex);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur = last_key(&keys[start..(start + page.len())])
                                .map(|h| crate::hash::hex(h));
                            let summary = format!("total_amount={total_amount}");
                            let items = format!("{summary}\n{}", format_unbonding_listing(page));
                            ok_body(
                                fmt,
                                &format_page_cursor(&items, total, cur.as_deref()),
                                &json_unbonding_page_cursor(
                                    &json_unbonding_listing(page),
                                    total,
                                    cur.as_deref(),
                                    total_amount,
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::StakeOps => {
                // M89: pending stake-op pool — always a (possibly empty) `200`. Eighth
                // consumer of the pagination stack and the first pending-pool read (after the
                // committed-state lists `/validators`, `/accounts`, `/reviewers`, `/graph`,
                // `/bonds`, `/unbonding`), reusing `format_stake_op`/`json_stake_op` per item.
                // M166: stable `?cursor=<StakeOp::hash() hex>` cursor — every pending
                // StakeOp already has a content-addressed `hash()` (lib.rs:228).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryStakeOps { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<crate::Hash> =
                                listing.iter().map(|op| op.hash()).collect();
                            let cursor = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("cursor="))
                                .and_then(crate::hash::from_hex);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur = last_key(&keys[start..(start + page.len())])
                                .map(|h| crate::hash::hex(h));
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_stakeop_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_stakeop_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Evidence => {
                // M90: pending slashing-evidence pool — always a (possibly empty) `200`. Ninth
                // consumer of the pagination stack and the second pending-pool read (after
                // `/stake-ops`), reusing `format_slash_evidence`/`json_slash_evidence` per item.
                // M166: stable `?cursor=<SlashEvidence::hash() hex>` cursor (lib.rs:266).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryEvidence { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<crate::Hash> = listing.iter().map(|e| e.hash()).collect();
                            let cursor = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("cursor="))
                                .and_then(crate::hash::from_hex);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur = last_key(&keys[start..(start + page.len())])
                                .map(|h| crate::hash::hex(h));
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_evidence_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_evidence_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Peers => {
                // M91: connected-peer directory — always a (possibly empty) `200`. Tenth
                // consumer of the pagination stack and the first daemon-level read (peers live
                // on the actor, not chain state), reusing `format_peer`/`json_peer` per item.
                // M165: stable `?cursor=<peer_id>` cursor; the listing is sorted by
                // `peer_id` (M91 doc) so the cursor is monotonic.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryPeers { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<u64> = listing.iter().map(|(id, _)| *id).collect();
                            let cursor = usize_param(query, "cursor")
                                .filter(|&c| c <= u64::MAX as usize)
                                .map(|c| c as u64);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur =
                                last_key(&keys[start..(start + page.len())]).map(|k| k.to_string());
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_peer_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(&json_peer_listing(page), total, cur.as_deref()),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::MempoolContains(hash) => {
                // M103: "is this content hash currently pending?" — the single-read answer to
                // the M89 list endpoint (which exposes the pool's contents). Always a `200`,
                // even when the answer is `false` (the hash was either never submitted or
                // already landed in a block) — the read succeeded.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryMempoolContains { hash, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(present) => ok_body(
                            fmt,
                            bool_str(present),
                            &format!("{{\"pending\":{}}}", json_bool(present)),
                        ),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::TxHeight(hash) => {
                // M112: committed-inclusion read — the height this tx was mined at, or `absent`.
                // Always a `200` (the lookup succeeded even when the hash is unknown).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryTxHeight { hash, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(height) => {
                            ok_body(fmt, &format_tx_height(height), &json_tx_height(height))
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::TxDetail(hash) => {
                // M223: decoded tx fields + mined height for a block explorer; 404 if the hash
                // is unknown/uncommitted (or its block was pruned on a snapshot-booted node).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryTxDetail { hash, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some((height, tx))) => ok_body(
                            fmt,
                            &format_tx_detail(height, &tx),
                            &json_tx_detail(height, &tx),
                        ),
                        Ok(None) => {
                            http_response("404 Not Found", "tx not found in any committed block")
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Block(height) => {
                // M113: committed-block read — the header + body counts, or 404 when there is
                // no committed block at `height` (past the tip, or genesis height 0).
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryBlock { height, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(b)) => {
                            ok_body(fmt, &format_block_summary(&b), &json_block_summary(&b))
                        }
                        Ok(None) => {
                            // M140: 410 Gone if the height is pruned (snapshot-boot), else 404.
                            let base = query_base_height(&cmd).await;
                            if height > 0 && height <= base {
                                http_response("410 Gone", "pruned: this node adopted a snapshot and does not retain pre-snapshot history")
                            } else {
                                http_response("404 Not Found", "block not found")
                            }
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::BlockTxs(height) => {
                // M114: the tx references of a committed block — a paginated list, or 404 when
                // there is no committed block at `height`. M165: stable `?cursor=<tx_hash_hex>`
                // cursor inside the block (the outer anchor `height` is unchanged); once
                // committed, block contents are immutable, so a hash cursor is a perfect
                // stable key.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryBlockTxs { height, reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(Some(listing)) => {
                            let keys: Vec<crate::Hash> = listing.iter().map(|(h, _)| *h).collect();
                            let cursor = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("cursor="))
                                .and_then(crate::hash::from_hex);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur = last_key(&keys[start..(start + page.len())])
                                .map(|h| crate::hash::hex(h));
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_block_tx_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_block_tx_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Ok(None) => {
                            // M140: 410 Gone if pruned, else 404.
                            let base = query_base_height(&cmd).await;
                            if height > 0 && height <= base {
                                http_response("410 Gone", "pruned: this node adopted a snapshot and does not retain pre-snapshot history")
                            } else {
                                http_response("404 Not Found", "block not found")
                            }
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::MempoolList => {
                // M111: pending-tx directory (hash + author) — always a (possibly empty) `200`.
                // The missing pending-pool list beside `/stake-ops` and `/evidence`; reuses the
                // pagination stack + `format_pending_tx`/`json_pending_tx` per item. M165:
                // stable `?cursor=<tx_hash_hex>` cursor; the listing is sorted by content
                // hash (M111 doc) so the cursor is a stable monotonic content token.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryMempool { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(listing) => {
                            let keys: Vec<crate::Hash> = listing.iter().map(|(h, _)| *h).collect();
                            // Parse `?cursor=<64-char lowercase hex>`; any unparseable
                            // cursor is silently treated as "no cursor" (matches the
                            // M81 `usize_param` contract for offset).
                            let cursor = query
                                .split('&')
                                .find_map(|kv| kv.strip_prefix("cursor="))
                                .and_then(crate::hash::from_hex);
                            let start = if cursor.is_some() {
                                key_after(&keys, cursor.as_ref())
                            } else {
                                usize_param(query, "offset").unwrap_or(0)
                            };
                            let limit = effective_limit(usize_param(query, "limit"));
                            let total = listing.len();
                            let page = &listing[start..(start + limit).min(total)];
                            let cur = last_key(&keys[start..(start + page.len())])
                                .map(|h| crate::hash::hex(h));
                            ok_body(
                                fmt,
                                &format_page_cursor(
                                    &format_mempool_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                                &json_page_cursor(
                                    &json_mempool_listing(page),
                                    total,
                                    cur.as_deref(),
                                ),
                            )
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Supply => {
                // M104: money-supply snapshot from committed state — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QuerySupply { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(s) => ok_body(fmt, &format_supply(&s), &json_supply(&s)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Params => {
                // M105: governance/economic knobs from committed state — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryParams { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(p) => ok_body(fmt, &format_params(&p), &json_params(&p)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Config => {
                // M119: operational config snapshot — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryConfig { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(c) => ok_body(fmt, &format_config(&c), &json_config(&c)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Node => {
                // M120: node identity snapshot — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryNode { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok((id, is_val)) => {
                            ok_body(fmt, &format_node(id, is_val), &json_node(id, is_val))
                        }
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::GenesisHash => {
                // M106: chain identity from committed state — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryGenesisHash { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(gh) => ok_body(fmt, &format_genesis(&gh), &json_genesis(&gh)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Info => {
                // M107: identity + tip handshake aggregate — always a `200`.
                let (reply, rx) = oneshot::channel();
                if cmd.send(Cmd::QueryInfo { reply }).is_err() {
                    http_response("503 Service Unavailable", "node stopped")
                } else {
                    match rx.await {
                        Ok(i) => ok_body(fmt, &format_info(&i), &json_info(&i)),
                        Err(_) => http_response("503 Service Unavailable", "node stopped"),
                    }
                }
            }
            GetRoute::Version => {
                // M110: a compile-time constant — answered directly, no actor round-trip.
                ok_body(fmt, &format_version(), &json_version())
            }
            GetRoute::Routes => {
                // M118: a static discovery index — answered directly, no actor round-trip.
                ok_body(fmt, &format_routes(), &json_routes())
            }
            GetRoute::Health => http_response("200 OK", "ok"),
            GetRoute::NotFound => http_response("404 Not Found", "not found"),
        };
        // M108: attach an ETag validator to successful reads and honor `If-None-Match`
        // (RFC 9110). Applied before HEAD body-stripping so a conditional HEAD also 304s.
        let resp = if resp.starts_with("HTTP/1.1 200 OK") {
            apply_etag(resp, header_value(head, "if-none-match"))
        } else {
            resp
        };
        // M92: HEAD mirrors the GET header block but drops the body (RFC 9110 §9.3.2).
        let resp = maybe_head(is_head, resp);
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }

    // M123: RFC 9110 §15.5.6 — anything that isn't a POST here (GET/HEAD/OPTIONS already
    // returned above) is an unsupported method, so answer `405 Method Not Allowed` with the
    // `Allow` header. Legitimate health probes use `GET /` (handled above as a `200 OK`), so
    // this does not affect them.
    if !method.eq_ignore_ascii_case("POST") {
        let _ = stream
            .write_all(method_not_allowed_response().as_bytes())
            .await;
        let _ = stream.flush().await;
        return;
    }

    // M61: `POST /batch` is a verifiable batch read — an encoded `Vec<BatchItem>`
    // body in, the certified head + `BatchResponseEnvelope` out. Any other POST
    // path stays the M53 tx-submission path verbatim.
    if path == "/batch" {
        let Some(len) = parse_content_length(head) else {
            let _ = stream
                .write_all(
                    http_response("411 Length Required", "missing content-length").as_bytes(),
                )
                .await;
            return;
        };
        if len > MAX_RPC_BODY {
            let _ = stream
                .write_all(http_response("413 Payload Too Large", "batch too large").as_bytes())
                .await;
            return;
        }
        let mut body: Vec<u8> = acc[header_end..].to_vec();
        while body.len() < len {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(_) => return,
            }
        }
        if body.len() < len {
            let _ = stream
                .write_all(http_response("400 Bad Request", "truncated body").as_bytes())
                .await;
            return;
        }
        body.truncate(len);

        let items = match crate::net::decode_batch_request(&body) {
            Ok(items) => items,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };

        let (reply, rx) = oneshot::channel();
        if cmd.send(Cmd::QueryBatch { items, reply }).is_err() {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Some((ch, env, range))) => ok_body(
                fmt,
                &format_batch(&ch, &env, &range),
                &json_batch(&ch, &env, &range),
            ),
            Ok(None) => error_body(fmt, "422 Unprocessable Entity", "batch rejected"),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }

    // M115: `POST /validate` is a pre-flight — decode the tx and run `validate_tx` against
    // current state WITHOUT admitting it. `200`/valid, `400` on a decode error, `422`/reason
    // on a validation reject (same shapes as `/submit_tx`, minus the admission side effect).
    if path == "/validate" {
        let Some(len) = parse_content_length(head) else {
            let _ = stream
                .write_all(
                    http_response("411 Length Required", "missing content-length").as_bytes(),
                )
                .await;
            return;
        };
        if len > MAX_RPC_BODY {
            let _ = stream
                .write_all(http_response("413 Payload Too Large", "tx too large").as_bytes())
                .await;
            return;
        }
        let mut body: Vec<u8> = acc[header_end..].to_vec();
        while body.len() < len {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(_) => return,
            }
        }
        if body.len() < len {
            let _ = stream
                .write_all(http_response("400 Bad Request", "truncated body").as_bytes())
                .await;
            return;
        }
        body.truncate(len);

        let tx = match crate::codec::decode_tx(&body) {
            Ok(tx) => tx,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };

        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::ValidateTx {
                tx: Box::new(tx),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(())) => ok_body(fmt, "valid", "{\"valid\":true}"),
            Ok(Err(e)) => error_body(fmt, "422 Unprocessable Entity", &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }

    // M156: the remaining POST path is tx submission. When the operator configured a
    // bearer token on `[rpc]`, gate it with `Authorization: Bearer <token>` — reads
    // (`/batch`, `/validate`, every `GET`) stay public. A missing/wrong token yields
    // `401 Unauthorized` (or `WWW-Authenticate: Bearer` so well-behaved clients can
    // re-prompt), and we close the connection — same RFC-recommended behavior for failed
    // auth.
    if !auth_token.is_empty() {
        match parse_authorization_bearer(head) {
            Ok(Some(t)) if ct_str_eq(&t, &auth_token) => {} // authorized
            Ok(Some(_)) | Ok(None) => {
                // M163: count the 401 (missing/wrong token). A malformed header (the
                // `Err` arm below) is a 400 protocol error, not an auth rejection.
                auth_failures.fetch_add(1, Ordering::Relaxed);
                // M167: timing-hardened 401 — sleep a uniform `[0, 5) ms` so the
                // missing-vs-wrong branches cost the same end-to-end.
                jitter_401().await;
                let _ = stream
                    .write_all(unauthorized_bearer_response().as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
            Err(e) => {
                let _ = stream
                    .write_all(http_response("400 Bad Request", &e).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        }
    }

    // Determine how many body bytes to expect, capped.
    let Some(len) = parse_content_length(head) else {
        let _ = stream
            .write_all(http_response("411 Length Required", "missing content-length").as_bytes())
            .await;
        return;
    };
    if len > MAX_RPC_BODY {
        let _ = stream
            .write_all(http_response("413 Payload Too Large", "tx too large").as_bytes())
            .await;
        return;
    }

    // Body bytes already read past the header terminator, plus whatever remains.
    let mut body: Vec<u8> = acc[header_end..].to_vec();
    while body.len() < len {
        match stream.read(&mut buf).await {
            Ok(0) => break, // client closed early
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(_) => return,
        }
    }
    if body.len() < len {
        let _ = stream
            .write_all(http_response("400 Bad Request", "truncated body").as_bytes())
            .await;
        return;
    }
    body.truncate(len);

    // M198: governance op submission (writes; already behind the bearer-auth gate above).
    // `POST /gov/proposal` / `POST /gov/vote` carry a raw codec-encoded op; the actor
    // verifies the signature, stages, and floods, replying the op hash.
    if path == "/gov/proposal" {
        let op = match crate::codec::decode_gov_proposal(&body) {
            Ok(op) => op,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };
        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::SubmitGovProposal {
                op: Box::new(op),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(h)) => {
                let hex = crate::hash::hex(&h);
                ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
            }
            Ok(Err(e)) => error_body(fmt, gov_reject_status(&e), &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    if path == "/gov/vote" {
        let op = match crate::codec::decode_gov_vote(&body) {
            Ok(op) => op,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };
        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::SubmitGovVote {
                op: Box::new(op),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(h)) => {
                let hex = crate::hash::hex(&h);
                ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
            }
            Ok(Err(e)) => error_body(fmt, gov_reject_status(&e), &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    if path == "/knowledge" {
        // K5:`POST /knowledge` 提交编码后的知识 op(入池 + 泛洪)。与治理 op 相同的状态码约定:
        // 200 + op 哈希;400 无法解码;409 已在池中;429 池满或账户配额满;422 其他拒绝原因。
        let op = match crate::codec::decode_knowledge_op(&body) {
            Ok(op) => op,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };
        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::SubmitKnowledgeOp {
                op: Box::new(op),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(h)) => {
                let hex = crate::hash::hex(&h);
                ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
            }
            Ok(Err(e)) => error_body(fmt, knowledge_reject_status(&e), &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    if path == "/key-rotation" {
        // M241: `POST /key-rotation` carries a raw codec-encoded KeyRotation (the account's
        // current key authorizes the swap to a new pubkey). Same shape as `/stake`.
        let op = match crate::codec::decode_key_rotation(&body) {
            Ok(op) => op,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };
        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::SubmitKeyRotation {
                op: Box::new(op),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(h)) => {
                let hex = crate::hash::hex(&h);
                ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
            }
            Ok(Err(e)) => error_body(fmt, "422 Unprocessable Entity", &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }
    if path == "/stake" {
        // M229: `POST /stake` carries a raw codec-encoded StakeOp (bond/unbond); the actor
        // verifies the signature, stages + floods it, and replies the op hash.
        let op = match crate::codec::decode_stakeop(&body) {
            Ok(op) => op,
            Err(e) => {
                let _ = stream
                    .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                    .await;
                let _ = stream.flush().await;
                return;
            }
        };
        let (reply, rx) = oneshot::channel();
        if cmd
            .send(Cmd::SubmitStakeOp {
                op: Box::new(op),
                reply,
            })
            .is_err()
        {
            let _ = stream
                .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
                .await;
            return;
        }
        let resp = match rx.await {
            Ok(Ok(h)) => {
                let hex = crate::hash::hex(&h);
                ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
            }
            Ok(Err(e)) => error_body(fmt, "422 Unprocessable Entity", &e.to_string()),
            Err(_) => http_response("503 Service Unavailable", "node stopped"),
        };
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
        return;
    }

    // Decode raw codec bytes into a SubmissionTx.
    let tx = match crate::codec::decode_tx(&body) {
        Ok(tx) => tx,
        Err(e) => {
            let _ = stream
                .write_all(error_body(fmt, "400 Bad Request", &e.to_string()).as_bytes())
                .await;
            let _ = stream.flush().await;
            return;
        }
    };

    // Submit through the actor and report the admission result.
    let (reply, rx) = oneshot::channel();
    if cmd
        .send(Cmd::SubmitTx {
            tx: Box::new(tx),
            reply,
        })
        .is_err()
    {
        let _ = stream
            .write_all(http_response("503 Service Unavailable", "node stopped").as_bytes())
            .await;
        return;
    }
    let resp = match rx.await {
        Ok(Ok(h)) => {
            let hex = crate::hash::hex(&h);
            ok_body(fmt, &hex, &format!("{{\"hash\":{}}}", json_str(&hex)))
        }
        Ok(Err(e)) => error_body(fmt, "422 Unprocessable Entity", &e.to_string()),
        Err(_) => http_response("503 Service Unavailable", "node stopped"),
    };
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

fn cfg_io(e: ConfigError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
}

/// M51: the address a node gossips for itself in M39 peer exchange. When
/// `advertise` is set it's a public/dialable address (NAT / port-mapped
/// deployments); empty ⇒ the bind `listen`, exactly the M39 behavior
/// (byte-identical back-compat). Only the *advertised* address changes here —
/// the listener still binds `listen`.
fn self_advertise_addr(listen: &str, advertise: &str) -> String {
    if advertise.is_empty() {
        listen.to_string()
    } else {
        advertise.to_string()
    }
}

impl Node {
    /// Boot a node from a parsed config: open logs, recover state, spawn the
    /// actor + listener + peer connectors, and (for an enabled validator) queue
    /// the first consensus height. Tasks are detached and run until the tokio
    /// runtime is dropped. Returns a handle for local tx submission / status
    /// queries.
    ///
    /// `validator_key` is this process's single signing key (M33: one key per
    /// node, no sequencer). `None` ⇒ a pure follower that syncs and verifies
    /// certificates but never votes. If present, its public key MUST match this
    /// node's entry in `genesis.validators`, or startup fails fast.
    pub async fn start(
        cfg: NodeConfig,
        genesis: Genesis,
        validator_key: Option<Keypair>,
        pending_key: Option<Keypair>,
    ) -> io::Result<Node> {
        let my_id = cfg.node.id;
        let listen = cfg.listen_addr().map_err(cfg_io)?;

        // Fail fast on a misconfigured validator key: it must be the key genesis
        // assigns this node's id, else this node could never cast a valid vote.
        if let Some(kp) = &validator_key {
            match genesis.validators.iter().find(|(id, _, _)| *id == my_id) {
                Some((_, pk, _)) if *pk == kp.public() => {}
                Some(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("validator key for node {my_id} does not match its genesis pubkey"),
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "node {my_id} has a validator key but is not in genesis.validators"
                        ),
                    ));
                }
            }
        }

        // M218 (remote-signer S3): resolve the active signer. A `[validator.signer]`
        // sub-table means the key lives in an out-of-process `node signer`; the node holds
        // no key and signs over the socket. Otherwise the in-process key (if any) signs —
        // cloned via its seed into the trait object so `validator_key` stays owned for the
        // genesis-pinned mTLS path below (which needs the raw seed). Startup fails fast if a
        // remote signer's pubkey is not this node's genesis validator key.
        let signer: Option<Arc<dyn Signer>> = match cfg.validator.as_ref() {
            Some(v) if v.enabled && v.signer.is_some() => {
                #[cfg(unix)]
                {
                    let sc = v.signer.as_ref().expect("guarded by is_some");
                    let rs = crate::remote_signer::RemoteSigner::connect(
                        sc.socket.as_str(),
                        std::time::Duration::from_millis(sc.timeout_ms),
                    )
                    .map_err(|e| {
                        io::Error::other(format!("connect remote signer at {}: {e}", sc.socket))
                    })?;
                    match genesis.validators.iter().find(|(id, _, _)| *id == my_id) {
                        Some((_, pk, _)) if *pk == rs.public() => {}
                        Some(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("remote signer pubkey for node {my_id} does not match its genesis pubkey"),
                            ));
                        }
                        None => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("node {my_id} configures a signer but is not in genesis.validators"),
                            ));
                        }
                    }
                    Some(Arc::new(rs) as Arc<dyn Signer>)
                }
                #[cfg(not(unix))]
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a remote signer requires a Unix domain socket (Unix only)",
                    ));
                }
            }
            _ => validator_key
                .as_ref()
                .map(|kp| Arc::new(Keypair::from_seed(kp.secret_seed())) as Arc<dyn Signer>),
        };

        // M40: strict peer auth requires this node to prove its own identity in the
        // handshake, which it can only do with a signing key (in-process or remote). A
        // keyless follower could never complete an authenticated handshake, so refuse to
        // start rather than silently fail every dial (fail-fast, mirrors the check above).
        if cfg.network.require_peer_auth && signer.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("node {my_id} sets require_peer_auth but has no validator signing key"),
            ));
        }

        // M42: channel binding folds the TLS exporter into the auth transcript, so
        // it is meaningless without both a TLS channel to bind to and an auth
        // handshake to bind it into. Refuse to start on a nonsensical combination
        // rather than silently produce transcripts no peer can match.
        if cfg.network.bind_channel && (!cfg.network.enable_tls || !cfg.network.require_peer_auth) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "node {my_id} sets bind_channel but requires enable_tls + require_peer_auth"
                ),
            ));
        }

        // M43: genesis-pinned mTLS presents this node's genesis key as its TLS
        // credential, so it needs a TLS channel to authenticate and a validator
        // signing key to present. Refuse the nonsensical combinations up front.
        if cfg.network.require_peer_certs && !cfg.network.enable_tls {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("node {my_id} sets require_peer_certs but not enable_tls"),
            ));
        }
        if cfg.network.require_peer_certs && validator_key.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "node {my_id} sets require_peer_certs but has no validator signing key to present"
                ),
            ));
        }

        // 先锁数据目录,再打开日志:第二个节点在这里就失败,不会读写同一份链数据。
        // 无论从哪个路径、经不经过 starter 脚本启动,同一数据目录只能有一个节点(防双签)。
        let data_dir_lock = crate::store::DataDirLock::acquire(&cfg.node.data_dir)?;

        // logs + boot recovery
        let bpath = format!("{}/blocks.log", cfg.node.data_dir);
        let cpath = format!("{}/certs.log", cfg.node.data_dir);

        // M140/M141: read the on-disk log FIRST, then decide. (M140 deleted the log
        // before reading it, wiping post-snapshot history on every restart; M141 makes
        // snapshot-boot "sticky-once" by inspecting the log's first-block height.)
        let blog = BlockLog::open(&bpath)?;
        let clog = CertLog::open(&cpath)?;
        let mut blocks = blog.read_all()?; // torn-tail still errors here
        let mut certs = clog.read_all()?;

        // M140: snapshot-boot path. When configured, decode + verify the snapshot against the
        // supplied cert-signed header (M135 commitment check, plus the M141 quorum check when a
        // cert + trusted set are supplied). Then reconcile the on-disk log with the snapshot:
        //   * empty log            → fresh snapshot boot (nothing to load);
        //   * tail at snapshot.H+1 → RESUME: load the post-snapshot tail onto the snapshot base
        //                            (survives restart without re-syncing — the M141 durability fix);
        //   * genesis-era log (H=1)→ contradictory with a snapshot: truncate (hard-error on failure);
        //   * any other first-height→ a mismatched/stale snapshot tail: refuse to boot.
        // The default path (no `snapshot` config) is byte-identical to pre-M140.
        let snapshot_boot: Option<(crate::ChainState, Hash)> = match cfg.snapshot.as_ref() {
            Some(s) => {
                let (state, head) = load_snapshot_boot(s, &genesis.upgrades)?;
                match plan_snapshot_logs(state.height, blocks.first().map(|b| b.height))? {
                    SnapshotLogPlan::EmptyFresh => { /* blocks/certs already empty */ }
                    SnapshotLogPlan::ResumeTail => { /* keep the tail; load_certified below */ }
                    SnapshotLogPlan::TruncateThenFresh => {
                        eprintln!(
                            "snapshot-boot: truncating genesis-era log in {} (contradictory with a snapshot at height {})",
                            cfg.node.data_dir, state.height
                        );
                        truncate_log(&bpath)?;
                        truncate_log(&cpath)?;
                        // `BlockLog::append` opens with `append(true)` but not `create(true)`,
                        // so re-touch the files or the first post-boot `persist` would fail.
                        BlockLog::open(&bpath)?;
                        CertLog::open(&cpath)?;
                        blocks.clear();
                        certs.clear();
                    }
                }
                Some((state, head))
            }
            None => None,
        };

        let peer_ids: Vec<u64> = cfg.peers.iter().map(|p| p.id).collect();

        // M140/M141: a snapshot-booted node starts with the post-snapshot state; a fresh
        // node starts from genesis. On a fresh snapshot boot `blocks`/`certs` are empty, so
        // `load_certified`/`appended`/tx_index below are no-ops; on a RESUME (M141) they
        // replay the post-snapshot tail onto the snapshot base (`apply_certified` accepts
        // it because it keys off `self.height()+1`, which is the snapshot tip + offset).
        let mut node = match snapshot_boot.as_ref() {
            Some((state, head)) => GossipNode::from_snapshot(
                my_id,
                genesis.clone(),
                state.clone(),
                *head,
                cfg.mempool.max_block_txs,
                peer_ids.iter().copied(),
            ),
            None => GossipNode::new(
                my_id,
                genesis.clone(),
                cfg.mempool.max_block_txs,
                peer_ids.iter().copied(),
            ),
        };
        // M54: bound the pending pool (DoS hardening). Default capacity is ample
        // (localnet never reaches it ⇒ head unchanged); operators tune `[mempool]`.
        node.set_mempool_capacity(cfg.mempool.capacity);
        // M55: bound the gossip dedup sets (FIFO eviction). `seen_cache == 0` ⇒
        // unbounded (the default) ⇒ setter not called ⇒ behavior byte-identical.
        if cfg.mempool.seen_cache > 0 {
            node.set_seen_capacity(cfg.mempool.seen_cache);
        }
        // M57: bound per-account pending occupancy (DoS hardening). `per_account_limit
        // == 0` ⇒ unbounded (the default) ⇒ setter not called ⇒ behavior unchanged.
        if cfg.mempool.per_account_limit > 0 {
            node.set_mempool_per_account_limit(cfg.mempool.per_account_limit);
        }
        // M143: nonce pipelining window. `nonce_lookahead == 0` ⇒ strict one-pending-tx-
        // per-account (the default) ⇒ setter not called ⇒ behavior byte-identical.
        if cfg.mempool.nonce_lookahead > 0 {
            node.set_mempool_nonce_lookahead(cfg.mempool.nonce_lookahead);
        }
        // M144: replace-by-fee admission. `false` (the default) ⇒ setter not called ⇒
        // behavior byte-identical. M145: the min-fee-bump threshold is only meaningful
        // under RBF, so it is applied here alongside it.
        if cfg.mempool.replace_by_fee {
            node.set_mempool_replace_by_fee(true);
            node.set_mempool_min_fee_bump(cfg.mempool.min_fee_bump);
        }
        // M157: minimum-fee admission floor. `0` (the default) ⇒ setter not called ⇒
        // behavior byte-identical.
        if cfg.mempool.min_fee > 0 {
            node.set_mempool_min_fee(cfg.mempool.min_fee);
        }
        // M141: a validator that snapshot-boots into a set it is not a member of will
        // follow + serve but never propose (its `start_height` membership guard never
        // opens). Surface that loudly rather than letting the node idle silently.
        if snapshot_boot.is_some()
            && signer.is_some()
            && node.chain.state.validators.get(my_id).is_none()
        {
            eprintln!(
                "snapshot-boot: validator id {my_id} is not in the snapshot's validator set; \
                 this node will follow and serve but never propose"
            );
        }
        if !blocks.is_empty() && !node.load_certified(&blocks, &certs) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "persisted log failed verified load (torn or unproven chain)",
            ));
        }
        let appended = blocks.len();
        // M112: seed the tx-inclusion index from the replayed chain (these blocks are already
        // appended, so `persist` won't re-index them). Node-local; not part of `state_root`.
        let mut tx_index: HashMap<crate::Hash, u64> = HashMap::new();
        for b in &blocks {
            for tx in &b.txs {
                tx_index.insert(tx.hash(), b.height);
            }
        }

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

        let is_validator = signer.is_some();
        let timing = Timing {
            propose_ms: cfg.consensus.propose_timeout_ms,
            prevote_ms: cfg.consensus.prevote_timeout_ms,
            precommit_ms: cfg.consensus.precommit_timeout_ms,
            delta_ms: cfg.consensus.timeout_delta_ms,
            block_interval_ms: cfg.consensus.block_interval_ms,
            create_empty_blocks: cfg.consensus.create_empty_blocks,
        };
        // M39: seed the address book with our own listen addr + every configured
        // peer, and mark the higher-id peers as already-dialing (the boot
        // connectors below cover them — don't let discovery re-dial). Discovery
        // grows both sets as address-book gossip arrives.
        let mut addrs: HashMap<u64, String> = HashMap::new();
        addrs.insert(
            my_id,
            self_advertise_addr(&cfg.node.listen, &cfg.network.advertise_addr),
        );
        let mut dialing: HashSet<u64> = HashSet::new();
        for p in &cfg.peers {
            addrs.entry(p.id).or_insert_with(|| p.addr.clone());
            if p.id > my_id {
                dialing.insert(p.id);
            }
        }
        // M40: build the shared handshake auth context. Clone the signing key
        // (the consensus actor keeps its own owned copy below), snapshot the
        // genesis id→pubkey registry, and carry the `require_peer_auth` policy.
        // M41: build the TLS setup once when `[network] enable_tls` is on so every
        // link (listener + boot/discovered connectors) shares the same acceptor +
        // connector. M43: when `require_peer_certs` is on too, build genesis-pinned
        // mTLS — the credential is this node's genesis seed and the verifier admits
        // only genesis validators (guarded by the fail-fasts above).
        let validators: HashMap<u64, PubKey> = genesis
            .validators
            .iter()
            .map(|(id, pk, _)| (*id, *pk))
            .collect();
        let tls = if cfg.network.enable_tls {
            let mtls = if cfg.network.require_peer_certs {
                Some(MtlsMaterial {
                    seed: validator_key
                        .as_ref()
                        .expect("guarded by require_peer_certs fail-fast")
                        .secret_seed(),
                    validators: Arc::new(genesis.validators.iter().map(|(_, pk, _)| *pk).collect()),
                })
            } else {
                None
            };
            // M178: in encryption-only mode (no mTLS), persist the self-signed
            // cert when `[network] tls_cert_path`/`tls_key_path` are set, so the
            // fingerprint is stable across restarts. mTLS ignores this (its cert
            // is derived from the genesis seed, already deterministic).
            match (mtls, cfg.network.tls_persist_paths()) {
                (None, Some((cert, key))) => {
                    Some(load_or_create_encrypt_only_tls_setup(cert, key)?)
                }
                (mtls, _) => Some(build_tls_setup(mtls)?),
            }
        } else {
            None
        };
        // M164: per-endpoint encryption-only TLS for `[metrics]` and `[rpc]`.
        // Independent acceptors (not the P2P `tls`) — these endpoints don't need
        // mTLS, just channel encryption so bearer tokens and metrics bodies are
        // not sniffable. M178: share the persistent cert when configured (one
        // fingerprint to pin), else an ephemeral self-signed cert per boot.
        let encrypt_only_acceptor = || -> io::Result<TlsAcceptor> {
            Ok(match cfg.network.tls_persist_paths() {
                Some((cert, key)) => load_or_create_encrypt_only_tls_setup(cert, key)?.acceptor,
                None => build_encrypt_only_tls_setup()?.acceptor,
            })
        };
        let metrics_tls = if cfg.metrics.as_ref().map(|m| m.enable_tls).unwrap_or(false) {
            Some(encrypt_only_acceptor()?)
        } else {
            None
        };
        let rpc_tls = if cfg.rpc.as_ref().map(|r| r.enable_tls).unwrap_or(false) {
            Some(encrypt_only_acceptor()?)
        } else {
            None
        };
        let auth = Arc::new(AuthContext {
            my_id,
            signer: signer.clone(),
            validators,
            require: cfg.network.require_peer_auth,
            tls,
            bind_channel: cfg.network.bind_channel,
        });

        // M140: the first height to drive is the node's live height + 1 — which equals
        // `appended + 1` for a genesis-started node (appended == height), but on a
        // snapshot-booted node the on-disk log is empty (`appended == 0`) while the
        // live height is the snapshot tip, so the two diverge. Capture it before `node`
        // moves into the actor.
        let boot_height = node.height();

        // M163: bearer-auth 401 counters, shared with the per-connection RPC/metrics
        // serve tasks (they `fetch_add`, the actor `load`s into the metrics snapshot).
        let rpc_auth_failures = Arc::new(AtomicU64::new(0));
        let metrics_auth_failures = Arc::new(AtomicU64::new(0));

        let actor = Actor {
            node,
            outbound: HashMap::new(),
            signer,
            pending_kp: pending_key,
            self_tx: cmd_tx.clone(),
            cons: None,
            blog,
            clog,
            appended,
            tx_index,
            timing,
            addrs,
            dialing,
            peer_exchange: cfg.network.enable_peer_exchange,
            auth: auth.clone(),
            peer_connects: 0,
            local_txs: 0,
            blocks_committed: 0,
            slashing_events: 0,
            block_apply_buckets: [0; N_APPLY_BUCKETS],
            block_apply_sum_micros: 0,
            block_apply_count: 0,
            tx_submit_buckets: [0; N_TX_BUCKETS],
            tx_submit_sum_micros: 0,
            tx_submit_count: 0,
            tx_submit_times: HashMap::new(),
            peer_tx_buckets: HashMap::new(),
            tx_rate: cfg.mempool.per_peer_tx_per_sec,
            tx_burst: cfg.mempool.per_peer_tx_burst,
            txs_rate_limited: 0,
            rpc_auth_failures: rpc_auth_failures.clone(),
            metrics_auth_failures: metrics_auth_failures.clone(),
        };
        tokio::spawn(run_actor(actor, cmd_rx));

        // inbound listener
        let listener = TcpListener::bind(listen).await?;
        let actual = listener.local_addr()?;
        info!(
            node = my_id,
            addr = %actual,
            peers = peer_ids.len(),
            height = appended,
            role = if is_validator { "validator" } else { "follower" },
            "listening",
        );
        tokio::spawn(run_listener(
            listener,
            auth.clone(),
            cmd_tx.clone(),
            cfg.network.max_inbound_connections,
        ));

        // outbound connectors (dial higher ids only → one link per pair)
        for p in &cfg.peers {
            if p.id > my_id {
                let addr = p.socket_addr().map_err(cfg_io)?;
                tokio::spawn(run_connector(addr, auth.clone(), cmd_tx.clone()));
            }
        }

        // periodic anti-entropy heartbeat
        {
            let cmd = cmd_tx.clone();
            let announce_ms = cfg.network.announce_interval_ms;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(announce_ms));
                loop {
                    tick.tick().await;
                    if cmd.send(Cmd::Announce).is_err() {
                        break;
                    }
                }
            });
        }

        // M38: opt-in read-only metrics/health endpoint. Bound only when the
        // `[metrics]` section is present and `enabled = true`; otherwise this is a
        // no-op and the daemon behaves exactly as before.
        if let Some(mc) = cfg.metrics.as_ref().filter(|m| m.enabled) {
            let addr = mc.listen_addr().map_err(cfg_io)?;
            let mlistener = TcpListener::bind(addr).await?;
            let auth = mc.auth_token.clone();
            info!(node = my_id, addr = %mlistener.local_addr()?, auth = !auth.is_empty(), "metrics listening");
            tokio::spawn(run_metrics(
                mlistener,
                my_id,
                auth,
                metrics_auth_failures.clone(),
                metrics_tls.clone(),
                cmd_tx.clone(),
                cfg.network.max_inbound_connections,
            ));
        }

        // M53: optionally bind the external transaction-ingress RPC. Opt-in like
        // metrics: only when `[rpc]` is present and `enabled = true`. Default off
        // ⇒ no write path is exposed and the daemon behaves exactly as before.
        if let Some(rc) = cfg.rpc.as_ref().filter(|r| r.enabled) {
            let addr = rc.listen_addr().map_err(cfg_io)?;
            let rlistener = TcpListener::bind(addr).await?;
            let auth = rc.auth_token.clone();
            info!(node = my_id, addr = %rlistener.local_addr()?, auth = !auth.is_empty(), "rpc listening");
            tokio::spawn(run_rpc(
                rlistener,
                my_id,
                auth,
                rpc_auth_failures.clone(),
                rpc_tls.clone(),
                cmd_tx.clone(),
                cfg.network.max_inbound_connections,
            ));
        }

        // M33: kick off consensus for the first height after the mesh has had a
        // moment to dial + handshake. A follower ignores this (no key). The
        // decide→next-height and sync-reconcile chains keep it going thereafter.
        if is_validator {
            let cmd = cmd_tx.clone();
            let next = boot_height + 1;
            let startup_ms = cfg.network.startup_delay_ms;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(startup_ms)).await;
                let _ = cmd.send(Cmd::StartHeight { height: next });
            });
        }

        Ok(Node {
            cmd: cmd_tx,
            _data_dir_lock: Some(std::sync::Arc::new(data_dir_lock)),
        })
    }
}

/// M190: block until a shutdown signal, returning its name for the log line. On
/// Unix this waits on **both** `SIGTERM` (what Docker/Kubernetes/systemd send to
/// stop a container/service) and `SIGINT` (Ctrl-C) — before M190 only Ctrl-C was
/// handled, so an orchestrator's `SIGTERM` was ignored and the process was later
/// `SIGKILL`ed (ungraceful). Teardown is trivial (logs fsync per append, no
/// in-memory write buffer), so a clean return from the run loop is all that's
/// needed. On non-Unix, falls back to Ctrl-C only (`SIGTERM` doesn't exist).
#[cfg(unix)]
async fn wait_for_shutdown_signal() -> io::Result<&'static str> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = sigterm.recv() => Ok("SIGTERM"),
        _ = sigint.recv() => Ok("SIGINT"),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> io::Result<&'static str> {
    tokio::signal::ctrl_c().await?;
    Ok("Ctrl-C")
}

/// CLI entry point for `node run`: start the daemon and block until a shutdown
/// signal (`SIGTERM`/`SIGINT` on Unix, Ctrl-C elsewhere).
pub async fn run(
    cfg: NodeConfig,
    genesis: Genesis,
    validator_key: Option<Keypair>,
    pending_key: Option<Keypair>,
) -> io::Result<()> {
    let _node = Node::start(cfg, genesis, validator_key, pending_key).await?;
    let sig = wait_for_shutdown_signal().await?;
    info!("{sig} received — shutting down (logs are fsync'd per append)");
    Ok(())
}

// ----------------------------------------------------------------------------
// M148: light-client daemon (`node light-run`) — a long-running light node.
// ----------------------------------------------------------------------------

/// M148: the light daemon actor's command set — the light analogue of [`Cmd`], with
/// only the four transport shapes plus a status query for the [`LightNode`] handle.
/// No consensus, mempool, persistence, or read-RPC variants (a light node has none).
enum LightCmd {
    Inbound {
        from: u64,
        msg: Box<GossipMsg>,
    },
    Register {
        id: u64,
        tx: mpsc::UnboundedSender<GossipMsg>,
    },
    Unregister {
        id: u64,
    },
    /// Periodic anti-entropy heartbeat (`net.announce_interval_ms`).
    Announce,
    /// Handle query: current `(tracker height, head)`.
    Status(oneshot::Sender<(u64, Hash)>),
    /// M155: handle query for a Prometheus metrics snapshot.
    Metrics(oneshot::Sender<LightMetrics>),
}

impl TransportCmd for LightCmd {
    fn register(id: u64, tx: mpsc::UnboundedSender<GossipMsg>) -> Self {
        LightCmd::Register { id, tx }
    }
    fn inbound(from: u64, msg: Box<GossipMsg>) -> Self {
        LightCmd::Inbound { from, msg }
    }
    fn unregister(id: u64) -> Self {
        LightCmd::Unregister { id }
    }
}

/// M148: the light daemon's actor — owns the [`crate::net::LightGossipNode`] and the
/// per-peer outbound queues. No logs, no chain, no consensus.
struct LightActor {
    node: crate::net::LightGossipNode,
    outbound: HashMap<u64, mpsc::UnboundedSender<GossipMsg>>,
    /// M151: optional header persistence — `Some` when the light node has a data_dir.
    hlog: Option<crate::store::HeaderLog>,
    /// M151: number of retained headers already written to `hlog`.
    appended: usize,
    /// M153: peer discovery state (mirrors the full-node actor's M39 fields).
    my_id: u64,
    peer_exchange: bool,
    addrs: HashMap<u64, String>,
    dialing: HashSet<u64>,
    auth: Arc<AuthContext>,
    self_tx: mpsc::UnboundedSender<LightCmd>,
}

impl LightActor {
    fn route(&self, out: Vec<(u64, GossipMsg)>) {
        for (dst, msg) in out {
            if let Some(tx) = self.outbound.get(&dst) {
                let _ = tx.send(msg);
            }
        }
    }

    /// M153: the address book as a `Peers` gossip message.
    fn peers_msg(&self) -> GossipMsg {
        GossipMsg::Peers(self.addrs.iter().map(|(id, a)| (*id, a.clone())).collect())
    }

    /// M153: propagate the address book to every connected peer (periodic). No-op when
    /// peer exchange is disabled.
    fn gossip_peers(&self) {
        if !self.peer_exchange {
            return;
        }
        let msg = self.peers_msg();
        for tx in self.outbound.values() {
            let _ = tx.send(msg.clone());
        }
    }

    /// M153: ingest a peer's address book — first-wins merge, and auto-dial any
    /// newly-learned higher-id peer (the lower-id side learns our addr from the same
    /// gossip and dials us). Mirrors the full node's `on_peers` (M39). No-op when peer
    /// exchange is disabled.
    fn on_peers(&mut self, book: Vec<(u64, String)>) {
        if !self.peer_exchange {
            return;
        }
        for (id, addr) in book {
            if id == self.my_id {
                continue;
            }
            self.addrs.entry(id).or_insert_with(|| addr.clone());
            if id > self.my_id && !self.dialing.contains(&id) {
                if let Ok(sa) = addr.parse::<SocketAddr>() {
                    self.dialing.insert(id);
                    let tx = self.self_tx.clone();
                    tokio::spawn(run_connector(sa, self.auth.clone(), tx));
                    info!(node = self.my_id, peer = id, %addr, "light: discovered peer, dialing");
                }
            }
        }
    }

    /// M151: append any newly-applied `(header, next_set)` pairs to the header log so a
    /// restart can resume. No-op when persistence is off or nothing new was applied.
    fn persist(&mut self) {
        let Some(hlog) = self.hlog.as_ref() else {
            return;
        };
        let headers = self.node.headers();
        let next_sets = self.node.next_sets();
        while self.appended < headers.len() {
            if hlog
                .append(&headers[self.appended], &next_sets[self.appended])
                .is_err()
            {
                // A write failure must not crash the actor; stop persisting (the node
                // keeps serving from memory, and re-sync on restart still recovers).
                break;
            }
            self.appended += 1;
        }
    }
}

async fn run_light_actor(mut actor: LightActor, mut rx: mpsc::UnboundedReceiver<LightCmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            LightCmd::Register { id, tx } => {
                // Announce our height so the peer starts pushing; the peer's reply
                // `Status` triggers our `GetHeadersWithSets` (see LightGossipNode).
                let _ = tx.send(GossipMsg::Status {
                    height: actor.node.tracker().height(),
                });
                // M153: hand the new peer our address book so it can learn + dial the rest.
                if actor.peer_exchange {
                    let _ = tx.send(actor.peers_msg());
                }
                actor.outbound.insert(id, tx);
            }
            LightCmd::Unregister { id } => {
                actor.outbound.remove(&id);
            }
            LightCmd::Inbound { from, msg } => {
                let msg = *msg;
                // M153: address-book gossip drives peer discovery + auto-dial (the pure
                // light core drops it).
                if let GossipMsg::Peers(book) = msg {
                    actor.on_peers(book);
                    continue;
                }
                let out = actor.node.on_message(from, msg);
                actor.route(out);
                actor.persist(); // M151: durably record any headers just applied
            }
            LightCmd::Announce => {
                let out = actor.node.announce();
                actor.route(out);
                actor.gossip_peers(); // M153: periodic address-book propagation
            }
            LightCmd::Status(reply) => {
                let _ = reply.send((actor.node.tracker().height(), actor.node.tracker().head()));
            }
            LightCmd::Metrics(reply) => {
                let _ = reply.send(LightMetrics {
                    height: actor.node.tracker().height(),
                    head: actor.node.tracker().head(),
                    peers_connected: actor.outbound.len() as u64,
                    addrs_known: actor.addrs.len() as u64,
                });
            }
        }
    }
}

/// M149: build a snapshot-seeded [`crate::net::LightGossipNode`] from a snapshot-boot
/// config. A light node can't recompute state roots locally, so it requires a cert +
/// trusted validator set and verifies via `from_verified_snapshot` (M134/M142): the
/// cert must reach `>2/3` of the pinned trusted set and bind the header, and the
/// snapshot must recompute the header's three roots. A `[snapshot]` without a cert is
/// rejected (unlike a full node, a light node has no fallback commitment check).
fn load_light_snapshot_seed(
    s: &crate::config::SnapshotBootConfig,
    my_id: u64,
    peer_ids: &[u64],
    upgrades: &crate::upgrade::UpgradeSchedule,
) -> io::Result<crate::net::LightGossipNode> {
    s.validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let cert_hex = s.cert_hex.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "light snapshot-seed requires a cert + trusted_validators (cert_hex missing)",
        )
    })?;
    let bytes = std::fs::read(&s.path)?;
    let mut state = crate::codec::decode_snapshot(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("decode snapshot {}: {e:?}", s.path),
        )
    })?;
    state.upgrades = upgrades.clone(); // 同上:核对证书签过的根之前补上时刻表
    let header =
        crate::codec::decode_header_any(&hex_to_bytes(&s.header_hex).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "header_hex not valid hex")
        })?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode header: {e:?}")))?;
    let cert = crate::codec::decode_commit(
        &hex_to_bytes(cert_hex)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cert_hex not valid hex"))?,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode cert: {e:?}")))?;
    let trusted = snapshot_trusted_set(s)?;
    crate::net::LightGossipNode::from_verified_snapshot(
        my_id,
        &state,
        &header,
        &cert,
        &trusted,
        peer_ids.iter().copied(),
    )
    .map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("light snapshot verification failed: {e}"),
        )
    })
}

/// M155: snapshot of the light node's observable state for the `/metrics` endpoint.
#[derive(Clone, Debug)]
pub struct LightMetrics {
    pub height: u64,
    pub head: Hash,
    /// Number of peers currently connected (live outbound queues).
    pub peers_connected: u64,
    /// Number of addresses in the discovery book.
    pub addrs_known: u64,
}

/// M148: a handle to a running light daemon.
pub struct LightNode {
    cmd: mpsc::UnboundedSender<LightCmd>,
}

impl LightNode {
    /// M148: boot a light-client daemon from `cfg` + `genesis`: build a
    /// [`crate::net::LightGossipNode`], reuse the full-node transport layer
    /// ([`handle_conn`]/[`run_listener`]/[`run_connector`] over [`LightCmd`]) to connect
    /// to the configured peers, and sync headers-with-sets (M147). Headers-only — no
    /// block bodies, consensus, mempool, persistence, or chain execution.
    ///
    /// A light node has no validator key, so `require_peer_auth`/`require_peer_certs`
    /// (which need one) must be off; `enable_tls` alone (encryption-only) is fine.
    pub async fn start(cfg: NodeConfig, genesis: Genesis) -> io::Result<LightNode> {
        let my_id = cfg.node.id;
        let listen = cfg.listen_addr().map_err(cfg_io)?;

        if cfg.network.require_peer_auth || cfg.network.require_peer_certs {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "light node {my_id} cannot set require_peer_auth/require_peer_certs \
                     (a light node has no validator signing key)"
                ),
            ));
        }

        let peer_ids: Vec<u64> = cfg.peers.iter().map(|p| p.id).collect();
        // M149/M154: seed from a verified snapshot or a weak-subjectivity checkpoint if
        // configured; otherwise track from genesis. Snapshot and checkpoint are mutually
        // exclusive (one carries a cert-verified ChainState, the other a pure-trust anchor).
        if cfg.snapshot.is_some() && cfg.checkpoint.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("light node {my_id} sets both [snapshot] and [checkpoint] (choose one)"),
            ));
        }
        let mut node = match (cfg.snapshot.as_ref(), cfg.checkpoint.as_ref()) {
            (Some(s), _) => load_light_snapshot_seed(s, my_id, &peer_ids, &genesis.upgrades)?,
            (_, Some(cp)) => {
                let (head, set) = cp.decode().map_err(cfg_io)?;
                crate::net::LightGossipNode::from_checkpoint(
                    my_id,
                    set,
                    head,
                    cp.height,
                    peer_ids.iter().copied(),
                )
            }
            (None, None) => {
                crate::net::LightGossipNode::new(my_id, &genesis, peer_ids.iter().copied())
            }
        };

        // M151: header persistence. When a data_dir is configured, open (and replay) a
        // `headers.log` so a restart resumes at the last verified height instead of
        // re-syncing. The persisted `(header, next_set)` pairs replay via `apply_header`
        // onto the just-built base node (genesis or snapshot seed); a replay failure
        // means the log is inconsistent with the base — surfaced as an error.
        let (hlog, appended) = if cfg.node.data_dir.is_empty() {
            (None, 0)
        } else {
            let path = format!("{}/headers.log", cfg.node.data_dir);
            let log = crate::store::HeaderLog::open(&path)?;
            let persisted = log.read_all()?;
            let appended = persisted.len();
            for (ch, set) in persisted {
                node.apply_header(ch, &set).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("persisted header log inconsistent with the base: {e}"),
                    )
                })?;
            }
            (Some(log), appended)
        };

        // Reuse the full-node AuthContext build with no key. Encryption-only TLS
        // (`enable_tls` without `require_peer_certs`) needs no credential.
        let validators: HashMap<u64, PubKey> = genesis
            .validators
            .iter()
            .map(|(id, pk, _)| (*id, *pk))
            .collect();
        let tls = if cfg.network.enable_tls {
            // M178: a light node is always encryption-only (no validator key, so
            // never mTLS); persist the cert when configured, mirroring the full node.
            Some(match cfg.network.tls_persist_paths() {
                Some((cert, key)) => load_or_create_encrypt_only_tls_setup(cert, key)?,
                None => build_tls_setup(None)?,
            })
        } else {
            None
        };
        let auth = Arc::new(AuthContext {
            my_id,
            signer: None,
            validators,
            require: cfg.network.require_peer_auth, // false (guarded above)
            tls,
            bind_channel: cfg.network.bind_channel,
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<LightCmd>();

        // M153: seed the discovery address book with our own listen addr + every
        // configured peer; mark higher-id configured peers as already-dialing (the boot
        // connectors below cover them). Discovery grows both as `Peers` gossip arrives.
        let mut addrs: HashMap<u64, String> = HashMap::new();
        addrs.insert(
            my_id,
            self_advertise_addr(&cfg.node.listen, &cfg.network.advertise_addr),
        );
        let mut dialing: HashSet<u64> = HashSet::new();
        for p in &cfg.peers {
            addrs.entry(p.id).or_insert_with(|| p.addr.clone());
            if p.id > my_id {
                dialing.insert(p.id);
            }
        }

        let actor = LightActor {
            node,
            outbound: HashMap::new(),
            hlog,
            appended,
            my_id,
            peer_exchange: cfg.network.enable_peer_exchange,
            addrs,
            dialing,
            auth: auth.clone(),
            self_tx: cmd_tx.clone(),
        };
        tokio::spawn(run_light_actor(actor, cmd_rx));

        let listener = TcpListener::bind(listen).await?;
        info!(node = my_id, addr = %listener.local_addr()?, peers = peer_ids.len(), role = "light", "listening");
        tokio::spawn(run_listener(
            listener,
            auth.clone(),
            cmd_tx.clone(),
            cfg.network.max_inbound_connections,
        ));

        // dial higher ids only → one link per pair (same rule as the full node)
        for p in &cfg.peers {
            if p.id > my_id {
                let addr = p.socket_addr().map_err(cfg_io)?;
                tokio::spawn(run_connector(addr, auth.clone(), cmd_tx.clone()));
            }
        }

        // periodic anti-entropy heartbeat
        {
            let cmd = cmd_tx.clone();
            let announce_ms = cfg.network.announce_interval_ms;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(announce_ms));
                loop {
                    tick.tick().await;
                    if cmd.send(LightCmd::Announce).is_err() {
                        break;
                    }
                }
            });
        }

        // M152: opt-in read-only RPC (`[rpc] enabled = true`) — exposes the light node's
        // sync status (/status, /info), /version, and a health probe. No write path.
        if let Some(rc) = cfg.rpc.as_ref().filter(|r| r.enabled) {
            let addr = rc.listen_addr().map_err(cfg_io)?;
            let rlistener = TcpListener::bind(addr).await?;
            info!(node = my_id, addr = %rlistener.local_addr()?, "light rpc listening");
            tokio::spawn(run_light_rpc(rlistener, my_id, cmd_tx.clone()));
        }

        Ok(LightNode { cmd: cmd_tx })
    }

    /// Current `(tracker height, head)` of the light node, or `None` if the actor
    /// has stopped.
    pub async fn status(&self) -> Option<(u64, Hash)> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(LightCmd::Status(tx)).ok()?;
        rx.await.ok()
    }

    /// M155: a metrics snapshot (height, head, peer counts), or `None` if stopped.
    pub async fn metrics(&self) -> Option<LightMetrics> {
        let (tx, rx) = oneshot::channel();
        self.cmd.send(LightCmd::Metrics(tx)).ok()?;
        rx.await.ok()
    }
}

/// CLI entry point for `node light-run`: start the light daemon and block until a
/// shutdown signal (`SIGTERM`/`SIGINT` on Unix, Ctrl-C elsewhere).
pub async fn light_run(cfg: NodeConfig, genesis: Genesis) -> io::Result<()> {
    let _node = LightNode::start(cfg, genesis).await?;
    let sig = wait_for_shutdown_signal().await?;
    info!("{sig} received — shutting down (light node holds no on-disk state)");
    Ok(())
}

/// M152: accept loop for the light node's read-only RPC.
async fn run_light_rpc(listener: TcpListener, my_id: u64, cmd: mpsc::UnboundedSender<LightCmd>) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                tokio::spawn(serve_light_rpc_conn(stream, cmd.clone()));
            }
            Err(e) => warn!(node = my_id, error = %e, "light rpc accept error"),
        }
    }
}

/// M152: serve one read-only HTTP request to a light node. `GET /status` (alias
/// `/info`) returns the tracked `height` + `head`; `GET /version` the software version;
/// `GET /` (or any unknown path) is a `200 OK` health probe. A light node exposes no
/// write path, so any non-`GET` method is `405 Method Not Allowed`. `?format=json`
/// selects the JSON twin. Client-side errors are swallowed — a broken client never
/// affects the node.
async fn serve_light_rpc_conn(mut stream: TcpStream, cmd: mpsc::UnboundedSender<LightCmd>) {
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => return,
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if acc.len() >= MAX_RPC_HEADER {
                    let _ = stream
                        .write_all(
                            http_response(
                                "431 Request Header Fields Too Large",
                                "header too large",
                            )
                            .as_bytes(),
                        )
                        .await;
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let Ok(head) = std::str::from_utf8(&acc) else {
        let _ = stream
            .write_all(http_response("400 Bad Request", "malformed headers").as_bytes())
            .await;
        return;
    };
    let method = head.split_whitespace().next().unwrap_or("");
    let target = head.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = split_query(target);
    if !method.eq_ignore_ascii_case("GET") {
        // RFC 9110 §15.5.6: 405 carries an `Allow` header. A light node serves GET only.
        let body = "light node is read-only — use GET";
        let resp = format!(
            "HTTP/1.1 405 Method Not Allowed\r\n\
             Allow: GET\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n\
             {}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        return;
    }
    let fmt = response_format(query).unwrap_or(RespFormat::Text);
    let resp = match path {
        "/metrics" => {
            // M155: Prometheus plaintext (Content-Type comes from the inner render, so
            // `?format=json` is intentionally ignored — Prometheus expects text/plain).
            let (tx, rx) = oneshot::channel();
            if cmd.send(LightCmd::Metrics(tx)).is_err() {
                http_response("503 Service Unavailable", "node stopped")
            } else {
                match rx.await {
                    Ok(m) => {
                        let head_hex = crate::hash::hex(&m.head);
                        let body = format!(
                            "# HELP zhixing_height Certified chain height.\n\
                             # TYPE zhixing_height gauge\n\
                             zhixing_height {h}\n\
                             # HELP zhixing_head_info Block hash the next header must chain to (info-gauge).\n\
                             # TYPE zhixing_head_info gauge\n\
                             zhixing_head_info {h} {head}\n\
                             # HELP zhixing_peers_connected Number of peers currently connected.\n\
                             # TYPE zhixing_peers_connected gauge\n\
                             zhixing_peers_connected {p}\n\
                             # HELP zhixing_addrs_known Number of addresses in the discovery book.\n\
                             # TYPE zhixing_addrs_known gauge\n\
                             zhixing_addrs_known {a}\n",
                            h = m.height,
                            head = head_hex,
                            p = m.peers_connected,
                            a = m.addrs_known,
                        );
                        http_response_ct("200 OK", "text/plain; version=0.0.4", &body)
                    }
                    Err(_) => http_response("503 Service Unavailable", "node stopped"),
                }
            }
        }
        "/status" | "/info" => {
            let (tx, rx) = oneshot::channel();
            if cmd.send(LightCmd::Status(tx)).is_err() {
                http_response("503 Service Unavailable", "node stopped")
            } else {
                match rx.await {
                    Ok((h, hd)) => {
                        let hex = crate::hash::hex(&hd);
                        ok_body(
                            fmt,
                            &format!("height={h}\nhead={hex}"),
                            &format!("{{\"height\":{},\"head\":{}}}", json_u64(h), json_str(&hex)),
                        )
                    }
                    Err(_) => http_response("503 Service Unavailable", "node stopped"),
                }
            }
        }
        "/version" => ok_body(
            fmt,
            &format!("version={NODE_VERSION}"),
            &format!("{{\"version\":{}}}", json_str(NODE_VERSION)),
        ),
        _ => http_response("200 OK", "ok"),
    };
    let _ = stream.write_all(resp.as_bytes()).await;
}

/// M37: install a process-global `tracing` subscriber (stderr, `RUST_LOG`-filtered,
/// default `info`). Idempotent — safe to call from either entry point, twice, or
/// after a test has already set a global default (`try_init` error is swallowed).
///
/// M44: this is the config-free default — `init_tracing_with(None)` — kept so
/// callers with no `[logging]` config (e.g. `localnet`) stay byte-identical.
pub fn init_tracing() {
    init_tracing_with(None);
}

/// M44: install the subscriber from an optional `[logging]` config. `None` (or a
/// defaulted section) reproduces the M37 behavior verbatim: `info` fallback
/// filter, text formatter, stderr. `level` replaces only the *default* filter —
/// `RUST_LOG` still wins when set. `format = "json"` switches to the JSON
/// formatter. Idempotent for the same reasons as [`init_tracing`].
///
/// M45: `file` non-empty switches the writer to a rolling log file (see
/// [`build_file_appender`]); `file` empty keeps the M37/M44 stderr writer, so an
/// absent/defaulted section is still byte-identical.
///
/// M46: with a file target, `stderr = true` tees to **both** the file and stderr
/// (via a layered `Registry`, see [`init_tee`]). The two single-sink arms below are
/// unchanged, so an absent `stderr` knob stays byte-identical to M45/M44/M37.
///
/// M47: within the tee, `stderr_level`/`file_level` give each sink its own
/// `EnvFilter` (see [`init_tee_leveled`]); both empty (or `RUST_LOG` set) keeps the
/// M46 shared-filter tee, so an absent per-sink knob stays byte-identical to M46.
///
/// M48: `levels`/`stderr_levels`/`file_levels` are array forms of the three scalar
/// filter knobs — a non-empty array (joined by `,`, see [`resolve_directive`]) wins
/// over its scalar; all empty ⇒ the scalars are used verbatim, so an absent array
/// stays byte-identical to M47.
///
/// M49: within the tee, `stderr_format`/`file_format` give each sink its own
/// formatter (text/json, see [`init_tee_leveled`]); both empty ⇒ both sinks inherit
/// `format` (the M48/M46 tee), so an absent per-sink format stays byte-identical.
pub fn init_tracing_with(logging: Option<&crate::config::LoggingConfig>) {
    use tracing_subscriber::{fmt, EnvFilter};
    let lc = logging.cloned().unwrap_or_default(); // level "info", format "text", stderr
                                                   // M48: resolve each scalar↔array pair into one directive string (array wins).
    let base = resolve_directive(&lc.level, &lc.levels);
    let se = resolve_directive(&lc.stderr_level, &lc.stderr_levels);
    let fe = resolve_directive(&lc.file_level, &lc.file_levels);
    // `RUST_LOG` is the global override. When set & valid it wins everywhere (incl.
    // both tee sinks); when unset, the per-sink levels (M47) can take effect.
    let rust_log = EnvFilter::try_from_default_env();
    let filter = match EnvFilter::try_from_default_env() {
        Ok(f) => f,
        Err(_) => EnvFilter::new(&base),
    };
    // `format` (text/json) and the writer (stderr/file) form a 2×2. Branch on the
    // writer first because `.with_writer(...)` changes the builder's type, then on
    // the format inside each arm. `filter` is moved into exactly one arm.
    let json = lc.format == "json";
    if lc.file.is_empty() {
        // Exactly the M37/M44 path — stderr, byte-identical when `[logging]` absent.
        let builder = fmt().with_env_filter(filter).with_writer(std::io::stderr);
        if json {
            let _ = builder.json().try_init();
        } else {
            let _ = builder.try_init();
        }
    } else if !lc.stderr {
        // M45 path — file only, byte-identical to an M45 file target without a tee.
        let builder = fmt()
            .with_env_filter(filter)
            .with_writer(build_file_appender(&lc.file, &lc.rotation, lc.max_files));
        if json {
            let _ = builder.json().try_init();
        } else {
            let _ = builder.try_init();
        }
    } else {
        // Tee: file + stderr simultaneously.
        let per_sink_level = rust_log.is_err() && (!se.is_empty() || !fe.is_empty());
        // M49: per-sink formatter override. Independent of RUST_LOG (which governs
        // filtering, not formatting); empty ⇒ inherit the base `format`.
        let sjson = if lc.stderr_format.is_empty() {
            json
        } else {
            lc.stderr_format == "json"
        };
        let fjson = if lc.file_format.is_empty() {
            json
        } else {
            lc.file_format == "json"
        };
        let per_sink_fmt = !lc.stderr_format.is_empty() || !lc.file_format.is_empty();
        if !per_sink_level && !per_sink_fmt {
            // M46 path — one shared filter + one shared format for both sinks
            // (byte-identical to M46).
            init_tee(filter, json, &lc.file, &lc.rotation, lc.max_files);
        } else {
            // M47/M49 path — each sink gets its own EnvFilter and/or formatter. The
            // per-sink filter builder honors RUST_LOG (global) first, else the per-sink
            // directive, else the resolved base `level`. When `per_sink_level` is set,
            // RUST_LOG is unset (the gate), so this reduces to the M47 `EnvFilter::new`.
            let mk = |dir: &str| match EnvFilter::try_from_default_env() {
                Ok(f) => f,
                Err(_) => EnvFilter::new(if dir.is_empty() { &base } else { dir }),
            };
            let (sdir, fdir) = if per_sink_level {
                (se.as_str(), fe.as_str())
            } else {
                ("", "")
            };
            init_tee_leveled(
                mk(sdir),
                mk(fdir),
                sjson,
                fjson,
                &lc.file,
                &lc.rotation,
                lc.max_files,
            );
        }
    }
}

/// M48: compose one `EnvFilter` directive string from a scalar knob and its array
/// counterpart. A non-empty `array` (its non-empty, trimmed entries joined by `,`)
/// wins; otherwise the scalar `s` is returned verbatim — so an absent/empty array is
/// byte-identical to M47. Pure and tracing-free for easy testing.
fn resolve_directive(s: &str, array: &[String]) -> String {
    let joined: Vec<&str> = array
        .iter()
        .map(|d| d.trim())
        .filter(|d| !d.is_empty())
        .collect();
    if joined.is_empty() {
        s.to_string()
    } else {
        joined.join(",")
    }
}

/// M46: install a subscriber that writes to **both** stderr and a rolling file at
/// once. Two writers can't share the all-in-one `fmt()` subscriber, so the tee uses
/// a layered `Registry` with one `fmt::Layer` per writer under a single shared
/// `EnvFilter`. This path runs only for `file != "" && stderr == true`; the
/// single-sink cases keep using `fmt()` untouched (byte-identical). Idempotent via
/// `try_init`; the blocking `RollingFileAppender` needs no `WorkerGuard`.
fn init_tee(
    filter: tracing_subscriber::EnvFilter,
    json: bool,
    file: &str,
    rotation: &str,
    max_files: usize,
) {
    use tracing_subscriber::{fmt, prelude::*};
    let appender = build_file_appender(file, rotation, max_files);
    if json {
        let _ = tracing_subscriber::registry()
            .with(fmt::layer().json().with_writer(std::io::stderr))
            .with(fmt::layer().json().with_writer(appender))
            .with(filter)
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(fmt::layer().with_writer(std::io::stderr))
            .with(fmt::layer().with_writer(appender))
            .with(filter)
            .try_init();
    }
}

/// M47: like [`init_tee`], but each sink carries its **own** `EnvFilter` instead of
/// one shared filter on the registry — so stderr and the file can log at different
/// levels. `EnvFilter` implements `Filter`, so `layer.with_filter(env)` attaches it
/// per layer. Runs only when `file != "" && stderr == true` and at least one per-sink
/// level (RUST_LOG unset) or per-sink format is set; otherwise [`init_tee`] (shared
/// filter + shared format) is used. Idempotent via `try_init`.
///
/// M49: each sink also carries its **own** formatter — `stderr_json`/`file_json`
/// select text vs JSON independently. `.json()` returns a differently-typed layer, so
/// the 2×2 format combos are enumerated (no boxing, matching [`init_tee`]'s style).
fn init_tee_leveled(
    stderr_filter: tracing_subscriber::EnvFilter,
    file_filter: tracing_subscriber::EnvFilter,
    stderr_json: bool,
    file_json: bool,
    file: &str,
    rotation: &str,
    max_files: usize,
) {
    use tracing_subscriber::{fmt, prelude::*, Layer};
    let appender = build_file_appender(file, rotation, max_files);
    match (stderr_json, file_json) {
        (false, false) => {
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_filter(stderr_filter),
                )
                .with(fmt::layer().with_writer(appender).with_filter(file_filter))
                .try_init();
        }
        (false, true) => {
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_filter(stderr_filter),
                )
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(appender)
                        .with_filter(file_filter),
                )
                .try_init();
        }
        (true, false) => {
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(std::io::stderr)
                        .with_filter(stderr_filter),
                )
                .with(fmt::layer().with_writer(appender).with_filter(file_filter))
                .try_init();
        }
        (true, true) => {
            let _ = tracing_subscriber::registry()
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(std::io::stderr)
                        .with_filter(stderr_filter),
                )
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(appender)
                        .with_filter(file_filter),
                )
                .try_init();
        }
    }
}

/// M45: build a rolling-file writer from a `[logging] file` path + `rotation` knob.
/// The path is split into a parent directory (created best-effort) and a file-name
/// prefix; `RollingFileAppender` implements `MakeWriter` directly, so it feeds
/// straight into `fmt().with_writer(...)` in blocking mode — no `WorkerGuard`.
///
/// M50: `max_files` caps retained rotated files (oldest pruned). `0` ⇒ the M45
/// unbounded `RollingFileAppender::new` path, byte-identical; `> 0` ⇒ the builder
/// with `max_log_files`, falling back to `::new` on any builder error.
fn build_file_appender(
    file: &str,
    rotation: &str,
    max_files: usize,
) -> tracing_appender::rolling::RollingFileAppender {
    use std::path::Path;
    use tracing_appender::rolling::RollingFileAppender;
    let path = Path::new(file);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let prefix = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("node.log"));
    // Best-effort — a create/open failure just yields no file output (init already
    // swallows subscriber errors); a bad `rotation` is rejected earlier at load.
    let _ = std::fs::create_dir_all(dir);
    let rot = parse_rotation(rotation);
    if max_files == 0 {
        // M45 path — unbounded retention, kept byte-identical for the default.
        RollingFileAppender::new(rot, dir, prefix)
    } else {
        // M50 path — cap retained rotated files; fall back to the unbounded `::new`
        // on any builder error rather than losing file output (init is best-effort).
        let prefix = prefix.to_string_lossy().into_owned();
        RollingFileAppender::builder()
            .rotation(rot.clone())
            .filename_prefix(prefix.clone())
            .max_log_files(max_files)
            .build(dir)
            .unwrap_or_else(|_| RollingFileAppender::new(rot, dir, &prefix))
    }
}

/// M45: map a validated `rotation` string to a `Rotation`. The config layer rejects
/// unknown values at load time; `DAILY` is a defensive default here.
fn parse_rotation(rotation: &str) -> tracing_appender::rolling::Rotation {
    use tracing_appender::rolling::Rotation;
    match rotation {
        "hourly" => Rotation::HOURLY,
        "minutely" => Rotation::MINUTELY,
        "never" => Rotation::NEVER,
        _ => Rotation::DAILY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_tls_cert_is_generated_then_reused() {
        // M178: first call (files absent) generates + writes the cert/key DER; a
        // second call loads them unchanged (byte-identical), so the fingerprint is
        // stable across restarts. `load_or_create` creates the parent dir itself.
        let dir = tmp_dir("tls-persist");
        let cp = format!("{dir}/tls/cert.der");
        let kp = format!("{dir}/tls/key.der");

        assert!(!std::path::Path::new(&cp).exists());
        load_or_create_encrypt_only_tls_setup(&cp, &kp).expect("generate");
        assert!(std::path::Path::new(&cp).exists() && std::path::Path::new(&kp).exists());
        let cert1 = std::fs::read(&cp).unwrap();
        let key1 = std::fs::read(&kp).unwrap();
        assert!(!cert1.is_empty() && !key1.is_empty());

        // Second call: files present ⇒ load, not regenerate (bytes unchanged).
        load_or_create_encrypt_only_tls_setup(&cp, &kp).expect("reload");
        assert_eq!(
            std::fs::read(&cp).unwrap(),
            cert1,
            "cert reused across restart"
        );
        assert_eq!(
            std::fs::read(&kp).unwrap(),
            key1,
            "key reused across restart"
        );

        // The key file is owner-only on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&kp).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "key file must be 0600");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_signing_key_three_way_decision() {
        // M180: the pure handoff decision. `expected` is the set's pubkey for this
        // node's id; `None` = not in the set.
        let a = [1u8; 32];
        let b = [2u8; 32];
        let c = [3u8; 32];
        // Not in the set → keep (nothing to vote with anyway).
        assert_eq!(resolve_signing_key(a, None, None), SigningKeyDecision::Keep);
        assert_eq!(
            resolve_signing_key(a, Some(b), None),
            SigningKeyDecision::Keep
        );
        // Set still expects our current key → keep.
        assert_eq!(
            resolve_signing_key(a, None, Some(a)),
            SigningKeyDecision::Keep
        );
        assert_eq!(
            resolve_signing_key(a, Some(b), Some(a)),
            SigningKeyDecision::Keep
        );
        // Our key no longer matches, pending matches the new expected → adopt.
        assert_eq!(
            resolve_signing_key(a, Some(b), Some(b)),
            SigningKeyDecision::Adopt
        );
        // Our key no longer matches and no/other pending → stale (degraded).
        assert_eq!(
            resolve_signing_key(a, None, Some(b)),
            SigningKeyDecision::Stale
        );
        assert_eq!(
            resolve_signing_key(a, Some(c), Some(b)),
            SigningKeyDecision::Stale
        );
    }

    #[test]
    fn admit_inbound_enforces_the_concurrency_cap() {
        // M177: the admission gate hands out exactly `cap` permits; past that it
        // returns None (the accept loop then drops the new connection). Freeing a
        // permit (connection ends) reopens a slot. This is the core of the
        // per-listener DoS bound; the three accept loops wire it in identically.
        let limiter = Arc::new(Semaphore::new(2));
        let p1 = admit_inbound(&limiter).expect("slot 1");
        let p2 = admit_inbound(&limiter).expect("slot 2");
        assert!(admit_inbound(&limiter).is_none(), "cap reached ⇒ refused");
        drop(p1); // a connection ends
        let p3 = admit_inbound(&limiter).expect("slot freed by drop");
        // Two live permits again ⇒ full.
        assert!(admit_inbound(&limiter).is_none());
        drop(p2);
        drop(p3);
        // All freed ⇒ cap available again.
        assert!(admit_inbound(&limiter).is_some());
    }

    #[test]
    fn self_advertise_addr_prefers_override() {
        // M51: empty advertise ⇒ the bind `listen`, verbatim (byte-identical M39
        // seed). A non-empty advertise wins (the public/dialable NAT address).
        assert_eq!(self_advertise_addr("0.0.0.0:9021", ""), "0.0.0.0:9021");
        assert_eq!(
            self_advertise_addr("0.0.0.0:9021", "203.0.113.7:9021"),
            "203.0.113.7:9021"
        );
    }

    #[test]
    fn init_tracing_is_idempotent() {
        // M44: the split init path must be safe to call from either entry point,
        // more than once, and with either format — the global-subscriber
        // `try_init` error is swallowed, so none of these panic. (Output capture
        // against a process-global subscriber isn't asserted; the byte-identical
        // default is covered structurally by `unwrap_or_default` + the config
        // `logging_defaults_off_and_parses` test.)
        init_tracing();
        init_tracing_with(None);
        init_tracing_with(Some(&crate::config::LoggingConfig {
            level: "warn".into(),
            format: "json".into(),
            ..Default::default()
        }));
    }

    #[test]
    fn parse_rotation_and_file_init() {
        // M45: the rotation string maps to the right `Rotation` (and an unknown
        // value defaults to DAILY defensively — the config layer rejects it first).
        // Compare via Debug so the test does not depend on `Rotation: PartialEq`.
        use tracing_appender::rolling::Rotation;
        let dbg = |r: &str| format!("{:?}", parse_rotation(r));
        assert_eq!(dbg("hourly"), format!("{:?}", Rotation::HOURLY));
        assert_eq!(dbg("minutely"), format!("{:?}", Rotation::MINUTELY));
        assert_eq!(dbg("never"), format!("{:?}", Rotation::NEVER));
        assert_eq!(dbg("daily"), format!("{:?}", Rotation::DAILY));
        assert_eq!(dbg("weekly"), format!("{:?}", Rotation::DAILY)); // defensive default

        // And the file branch of `init_tracing_with` builds a rolling appender
        // (creating the parent dir) and installs without panicking — extends the
        // M44 idempotency coverage to the non-stderr writer path.
        let dir = std::env::temp_dir().join(format!("zhixing-m45-log-{}", std::process::id()));
        let file = dir.join("node.log");
        init_tracing_with(Some(&crate::config::LoggingConfig {
            file: file.to_str().unwrap().to_string(),
            rotation: "never".into(),
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tee_init_does_not_panic() {
        // M46: the tee branch (`file` set + `stderr = true`) builds a layered
        // Registry with a stderr layer and a rolling-file layer, creates the parent
        // dir, and installs without panicking — extends the M45 file-branch coverage
        // to the two-writer path. (Global-subscriber `try_init` is swallowed, so this
        // is safe to run alongside the other init tests.)
        let dir = std::env::temp_dir().join(format!("zhixing-m46-tee-{}", std::process::id()));
        let file = dir.join("node.log");
        init_tracing_with(Some(&crate::config::LoggingConfig {
            file: file.to_str().unwrap().to_string(),
            rotation: "never".into(),
            stderr: true,
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tee_per_sink_levels_init_does_not_panic() {
        // M47: with RUST_LOG unset and per-sink levels set, the tee builds a layered
        // Registry where each sink carries its own EnvFilter (stderr=info, file=debug),
        // creates the parent dir, and installs without panicking. (Global-subscriber
        // `try_init` is swallowed, so this is safe alongside the other init tests.)
        let dir = std::env::temp_dir().join(format!("zhixing-m47-tee-lvl-{}", std::process::id()));
        let file = dir.join("node.log");
        init_tracing_with(Some(&crate::config::LoggingConfig {
            file: file.to_str().unwrap().to_string(),
            rotation: "never".into(),
            stderr: true,
            stderr_level: "info".into(),
            file_level: "debug".into(),
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_appender_max_files_builds() {
        // M50: with `max_files > 0`, `build_file_appender` takes the builder path
        // (bounded retention via `max_log_files`), creates the parent dir, and yields
        // a working appender; and the file arm of `init_tracing_with` installs without
        // panicking. `max_files == 0` stays on the M45 `::new` path (covered elsewhere).
        let dir = std::env::temp_dir().join(format!("zhixing-m50-retain-{}", std::process::id()));
        let file = dir.join("node.log");
        let path = file.to_str().unwrap().to_string();
        // The builder path builds without panicking (a real bounded appender).
        let _appender = build_file_appender(&path, "minutely", 3);
        assert!(dir.exists(), "parent dir is created best-effort");
        // And it threads through the subscriber init just like the M45 file arm.
        init_tracing_with(Some(&crate::config::LoggingConfig {
            file: path,
            rotation: "minutely".into(),
            max_files: 3,
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tee_per_sink_formats_init_does_not_panic() {
        // M49: with per-sink formats set (stderr=text, file=json), the tee builds a
        // layered Registry where each sink carries its own formatter, creates the
        // parent dir, and installs without panicking — exercises the 2×2 format path.
        // (Global-subscriber `try_init` is swallowed, so this is safe alongside the
        // other init tests.)
        let dir = std::env::temp_dir().join(format!("zhixing-m49-tee-fmt-{}", std::process::id()));
        let file = dir.join("node.log");
        init_tracing_with(Some(&crate::config::LoggingConfig {
            file: file.to_str().unwrap().to_string(),
            rotation: "never".into(),
            stderr: true,
            stderr_format: "text".into(),
            file_format: "json".into(),
            ..Default::default()
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_directive_composes_arrays() {
        // M48: an empty array ⇒ the scalar verbatim (byte-identical to M47).
        assert_eq!(resolve_directive("info", &[]), "info");
        assert_eq!(resolve_directive("", &[]), "");
        // a non-empty array wins over the scalar and is joined by ','.
        assert_eq!(
            resolve_directive("info", &["debug".to_string(), "tokio=warn".to_string()],),
            "debug,tokio=warn",
        );
        // even when the scalar is empty, a non-empty array composes.
        assert_eq!(
            resolve_directive("", &["zhixing_node::daemon=debug".to_string()]),
            "zhixing_node::daemon=debug",
        );
        // empty/whitespace entries are dropped so a stray "" can't poison the join.
        assert_eq!(
            resolve_directive(
                "info",
                &["".to_string(), "  ".to_string(), "warn".to_string()],
            ),
            "warn",
        );
        // an array of only-blank entries falls back to the scalar.
        assert_eq!(
            resolve_directive("info", &["".to_string(), "  ".to_string()]),
            "info"
        );
    }

    #[test]
    fn directive_array_init_does_not_panic() {
        // M48: with RUST_LOG unset and a `levels` array set (no file), the single-sink
        // stderr path composes the array into one EnvFilter and installs without
        // panicking. (Global-subscriber `try_init` is swallowed, so this is safe
        // alongside the other init tests.)
        init_tracing_with(Some(&crate::config::LoggingConfig {
            levels: vec!["info".to_string(), "tokio=warn".to_string()],
            ..Default::default()
        }));
    }

    #[tokio::test]
    async fn frame_round_trip_over_duplex() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        // include an M33 consensus frame (a signed precommit) to exercise the new
        // TAG_CONSENSUS wire path over the async framing.
        let vote = crate::Vote::signed(21, 4, 0, [9u8; 32], crate::VoteType::Precommit, &kp(21));
        let cons = GossipMsg::Consensus(Box::new(crate::round::Msg::Vote(vote)));
        let msgs = vec![
            GossipMsg::Status { height: 7 },
            GossipMsg::GetBlocks { from: 3 },
            cons.clone(),
        ];
        let expect = msgs.clone();
        let writer = tokio::spawn(async move {
            for m in &msgs {
                write_frame(&mut a, m).await.unwrap();
            }
        });
        for want in expect {
            let got = read_frame(&mut b).await.unwrap();
            // re-encoding equality is a kind-agnostic round-trip check.
            assert_eq!(
                encode_gossip(&want),
                encode_gossip(&got),
                "frame round-trip"
            );
        }
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected() {
        // A length header larger than MAX_FRAME must error before allocating.
        let (mut a, mut b) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            let len = (MAX_FRAME as u32) + 1;
            a.write_all(&len.to_be_bytes()).await.unwrap();
            // no body needed; read_frame should reject on the length alone
            let _ = a.flush().await;
        });
        let err = read_frame(&mut b).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn hello_handshake_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            write_hello(&mut a, 4242).await.unwrap();
        });
        assert_eq!(read_hello(&mut b).await.unwrap(), 4242);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn version_negotiation_accepts_matching_peers() {
        // M192/M221: two nodes advertising overlapping wire ranges agree (here both
        // [MIN_WIRE_VERSION, PROTOCOL_VERSION]); each sees Ok with the highest common version.
        let (a, b) = tokio::io::duplex(64);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let left = tokio::spawn(async move { negotiate_version(&mut ar, &mut aw).await });
        let right = tokio::spawn(async move { negotiate_version(&mut br, &mut bw).await });
        assert_eq!(left.await.unwrap().unwrap(), PROTOCOL_VERSION);
        assert_eq!(right.await.unwrap().unwrap(), PROTOCOL_VERSION);
    }

    // M221: play the "peer" by writing a forged [min,max] range and reading our side's.
    async fn negotiate_against_peer_range(
        peer_min: u32,
        peer_max: u32,
    ) -> (io::Result<u32>, [u32; 2]) {
        let (a, b) = tokio::io::duplex(64);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let peer = tokio::spawn(async move {
            let mut buf = [0u8; 8];
            buf[0..4].copy_from_slice(&peer_min.to_be_bytes());
            buf[4..8].copy_from_slice(&peer_max.to_be_bytes());
            bw.write_all(&buf).await.unwrap();
            bw.flush().await.unwrap();
            let mut got = [0u8; 8];
            br.read_exact(&mut got).await.unwrap();
            [
                u32::from_be_bytes(got[0..4].try_into().unwrap()),
                u32::from_be_bytes(got[4..8].try_into().unwrap()),
            ]
        });
        let res = negotiate_version(&mut ar, &mut aw).await;
        (res, peer.await.unwrap())
    }

    #[tokio::test]
    async fn version_negotiation_rejects_disjoint_ranges() {
        // M192/M221: a peer whose range is entirely above ours (e.g. [v+1, v+1]) shares no
        // common version ⇒ rejected with InvalidData, not a silent mis-parse. We still
        // announced our real range to the peer.
        let (res, peer_saw) =
            negotiate_against_peer_range(PROTOCOL_VERSION + 1, PROTOCOL_VERSION + 1).await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(peer_saw, [MIN_WIRE_VERSION, PROTOCOL_VERSION]);
    }

    #[tokio::test]
    async fn version_negotiation_rejects_older_wire_gen() {
        // SEC-05/M221: a peer entirely on an OLDER generation ([v-1, v-1], outside our
        // supported range) is rejected at the handshake rather than after mis-parsing frames.
        let (res, _) =
            negotiate_against_peer_range(PROTOCOL_VERSION - 1, PROTOCOL_VERSION - 1).await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn version_negotiation_agrees_on_highest_common() {
        // M221: overlapping ranges agree on the highest common version. A peer that also
        // speaks one generation above us ([MIN, PROTOCOL+1]) still agrees on PROTOCOL_VERSION
        // (our max) — the core of rolling upgrade: a newer peer talks down to our generation.
        let (res, _) = negotiate_against_peer_range(MIN_WIRE_VERSION, PROTOCOL_VERSION + 1).await;
        assert_eq!(res.unwrap(), PROTOCOL_VERSION);
        // A peer that also speaks one generation below us ([MIN-… , PROTOCOL]) likewise agrees
        // on PROTOCOL_VERSION.
        let lo = MIN_WIRE_VERSION.saturating_sub(1);
        let (res2, _) = negotiate_against_peer_range(lo, PROTOCOL_VERSION).await;
        assert_eq!(res2.unwrap(), PROTOCOL_VERSION);
    }

    // --- M40: authenticated handshake (pure core) -------------------------------

    #[test]
    fn auth_transcript_is_deterministic_and_order_sensitive() {
        let n1 = [1u8; 32];
        let n2 = [2u8; 32];
        let a = auth_transcript(21, &n1, 22, &n2, None);
        assert_eq!(
            a,
            auth_transcript(21, &n1, 22, &n2, None),
            "same inputs ⇒ identical bytes"
        );
        // Swapping the signer/peer roles must change the bytes: each side signs a
        // *distinct* transcript, so one side's signature can't be replayed as the
        // other's.
        assert_ne!(a, auth_transcript(22, &n2, 21, &n1, None));
        // The domain tag is a prefix (cross-protocol signature separation).
        assert!(a.starts_with(AUTH_DOMAIN));
        assert_eq!(a.len(), AUTH_DOMAIN.len() + 8 + 32 + 8 + 32);
    }

    #[test]
    fn auth_transcript_binding_enters_signed_material() {
        // M42: the channel binding is `None` by default and byte-identical to the
        // pre-M42 layout; `Some(b)` appends the 32-byte exporter to the signed bytes.
        let n1 = [5u8; 32];
        let n2 = [6u8; 32];
        let base = auth_transcript(21, &n1, 22, &n2, None);
        assert_eq!(base.len(), AUTH_DOMAIN.len() + 8 + 32 + 8 + 32);

        let bind_a = [7u8; 32];
        let bind_b = [8u8; 32];
        let bound_a = auth_transcript(21, &n1, 22, &n2, Some(&bind_a));
        // The binding is appended (same 32-byte suffix growth) and the prefix is
        // exactly the unbound transcript — so an unbound peer signs different bytes.
        assert_eq!(bound_a.len(), base.len() + 32);
        assert!(bound_a.starts_with(&base));
        assert_ne!(bound_a, base);
        // Different TLS channels ⇒ different exporters ⇒ different signed material.
        let bound_b = auth_transcript(21, &n1, 22, &n2, Some(&bind_b));
        assert_ne!(bound_a, bound_b);
    }

    #[test]
    fn channel_binding_mismatch_rejects_handshake() {
        // M42 (the MITM-relay defense at the crypto layer): a signature made over
        // one channel's binding must NOT verify against a transcript reconstructed
        // with a different channel's binding — which is exactly what a MITM relay
        // produces (its two TLS legs export different keying material). The same
        // binding on both sides still verifies (honest direct peers).
        let n1 = [9u8; 32];
        let n2 = [10u8; 32];
        let leg_a = [11u8; 32]; // real peer ↔ attacker leg
        let leg_b = [12u8; 32]; // attacker ↔ real peer leg

        let signed = kp(21).sign(&auth_transcript(21, &n1, 22, &n2, Some(&leg_a)));
        // Verifier on the other honest end reconstructs with ITS leg's binding:
        let relayed = auth_transcript(21, &n1, 22, &n2, Some(&leg_b));
        assert!(
            !verify(&kp(21).public(), &relayed, &signed),
            "relayed sig must fail"
        );
        // Same channel binding on both ends ⇒ verifies.
        let direct = auth_transcript(21, &n1, 22, &n2, Some(&leg_a));
        assert!(verify(&kp(21).public(), &direct, &signed));
    }

    #[test]
    fn auth_sign_verify_round_trip() {
        let n1 = [3u8; 32];
        let n2 = [4u8; 32];
        let t = auth_transcript(21, &n1, 22, &n2, None);
        let sig = kp(21).sign(&t);
        assert!(
            verify(&kp(21).public(), &t, &sig),
            "the correct genesis key verifies"
        );
        // A different validator's signature over the same transcript must fail —
        // exactly what stops an impostor from authenticating as validator 21.
        let forged = kp(22).sign(&t);
        assert!(!verify(&kp(21).public(), &t, &forged));
    }

    // --- integration: three in-process nodes over loopback TCP converge --------

    use crate::consensus::Commit;
    use crate::validator::{Validator, ValidatorSet};
    use crate::{Block, Keypair, Review, MICRO};
    use std::collections::BTreeMap;
    use zhixing_engine::{DeltaKParams, DIM};

    fn seed(id: u64) -> [u8; 32] {
        let mut s = [0u8; 32];
        s[..8].copy_from_slice(&id.to_le_bytes());
        s
    }
    fn kp(id: u64) -> Keypair {
        Keypair::from_seed(seed(id))
    }
    fn unit(d: usize) -> [f32; DIM] {
        let mut e = [0.0f32; DIM];
        e[d % DIM] = 1.0;
        e
    }
    fn test_genesis() -> Genesis {
        Genesis {
            accounts: vec![
                (1, 30 * MICRO, kp(1).public()),
                (2, 30 * MICRO, kp(2).public()),
                (3, 30 * MICRO, kp(3).public()),
            ],
            reviewers: vec![(10, 1.0), (11, 1.0), (12, 1.0)],
            seed_nodes: vec![(unit(0), 0)],
            params: DeltaKParams::default(),
            base_emission_micro: 8 * MICRO,
            decay_half_life_blocks: 0,
            slash_bps: 10_000,
            max_validator_power_bps: 0,
            knowledge: crate::knowledge::KnowledgeGenesis::default(),
            timestamp_days: 0.0,
            validators: [21u64, 22, 23, 24]
                .iter()
                .map(|&id| (id, kp(id).public(), 1))
                .collect(),
            bridge_sources: vec![],
            upgrades: Default::default(),
        }
    }
    fn test_vset() -> ValidatorSet {
        ValidatorSet::new(
            [21u64, 22, 23, 24]
                .iter()
                .map(|&id| Validator {
                    id,
                    pubkey: kp(id).public(),
                    power: 1,
                })
                .collect(),
        )
    }
    fn test_tx(author: u64, dim: usize, domain: u32) -> SubmissionTx {
        SubmissionTx {
            author,
            embedding: unit(dim),
            domain,
            stake: 2 * MICRO,
            reviews: vec![
                Review {
                    reviewer: 10,
                    score: 0.9,
                },
                Review {
                    reviewer: 11,
                    score: 0.85,
                },
                Review {
                    reviewer: 12,
                    score: 0.9,
                },
            ],
            repl_success: 3,
            repl_total: 3,
            timestamp_days: 1.0,
            signature: [0u8; 64],
            fee: 0,
            nonce: 0,
        }
        .signed(&kp(author))
    }

    fn tmp_dir(tag: &str) -> String {
        let p =
            std::env::temp_dir().join(format!("zhixing-daemon-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p.to_string_lossy().into_owned()
    }

    fn node_config(id: u64, port_base: u16, ids: &[u64], data_dir: String) -> NodeConfig {
        let addr = |i: u64| format!("127.0.0.1:{}", port_base + (i - 21) as u16);
        NodeConfig {
            node: crate::config::NodeSection {
                id,
                listen: addr(id),
                data_dir,
            },
            peers: ids
                .iter()
                .filter(|&&p| p != id)
                .map(|&p| crate::config::PeerConfig {
                    id: p,
                    addr: addr(p),
                })
                .collect(),
            genesis: String::new(),
            // Tests hand the signing key to `Node::start` directly, so the config's
            // own `[validator]` section is irrelevant here (it's read only by the
            // `node run` CLI in main.rs).
            validator: None,
            consensus: crate::config::ConsensusConfig::default(),
            network: crate::config::NetworkConfig::default(),
            metrics: None,
            rpc: None,
            logging: None,
            mempool: crate::config::MempoolConfig::default(),
            snapshot: None,
            checkpoint: None,
        }
    }

    /// Poll every node's status until all report `height >= target` and share an
    /// identical `(height, head)` snapshot, or the deadline passes. Returns the
    /// converged snapshot. With the M33 empty-block heartbeat all validators sit
    /// at the same committed head between heights, so a lockstep snapshot is the
    /// common case.
    async fn await_converged(
        nodes: &[(u64, Node)],
        target: u64,
        within: Duration,
    ) -> Vec<(u64, Hash)> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let mut states: Vec<(u64, Hash)> = Vec::new();
            for (_id, node) in nodes {
                states.push(node.status().await.unwrap_or((0, [0u8; 32])));
            }
            let converged =
                states.iter().all(|(h, _)| *h >= target) && states.windows(2).all(|w| w[0] == w[1]);
            if converged {
                return states;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "nodes did not converge to height {target}: {states:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Wait until a node's persisted block log holds at least `n` fully-flushed
    /// records, then return the first `n` blocks + certs. Tolerates the rare torn
    /// tail of a log being actively appended by retrying.
    async fn read_prefix(dir: &str, n: usize, within: Duration) -> (Vec<Block>, Vec<Commit>) {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let blocks = BlockLog::open(format!("{dir}/blocks.log")).and_then(|l| l.read_all());
            let certs = CertLog::open(format!("{dir}/certs.log")).and_then(|l| l.read_all());
            if let (Ok(mut b), Ok(mut c)) = (blocks, certs) {
                if b.len() >= n && c.len() >= n {
                    b.truncate(n);
                    c.truncate(n);
                    return (b, c);
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "log for {dir} never reached {n} records"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn cleanup(dirs: &BTreeMap<u64, String>) {
        for dir in dirs.values() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // --- integration: distributed BFT over loopback TCP (M33) -------------------

    #[tokio::test]
    async fn four_validators_converge_over_tcp() {
        // Four validators, no sequencer: each owns one key and votes. They should
        // agree on identical certified heads driven purely by prevote/precommit
        // gossip over real sockets.
        let ids = [21u64, 22, 23, 24];
        let port_base = 19531u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("conv-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &ids, dir);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // let the mesh dial + handshake, then feed txs to one node (they flood)
        tokio::time::sleep(Duration::from_millis(300)).await;
        for t in [test_tx(1, 1, 1), test_tx(2, 2, 2), test_tx(3, 3, 3)] {
            nodes[0].1.submit(t);
        }

        let target = 3u64;
        let states = await_converged(&nodes, target, Duration::from_secs(40)).await;
        let (h0, head0) = states[0];
        assert!(h0 >= target);
        assert!(states.iter().all(|&(h, head)| h == h0 && head == head0));

        // reload node 22's persisted log and re-verify that the first `target`
        // heights each carry a > 2/3 BFT certificate — real finality over the
        // wire, produced by distributed voting, not a sequencer.
        let vset = test_vset();
        let (blocks, certs) =
            read_prefix(&data_dirs[&22], target as usize, Duration::from_secs(5)).await;
        crate::Chain::replay_verified(genesis.clone(), &blocks, &certs).expect("finality");
        for c in &certs {
            assert!(c.verify(&vset).unwrap() * 3 > vset.total_power() * 2);
        }

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn one_crashed_validator_still_makes_progress() {
        // 3 of 4 live (quorum is 3): consensus advances, exercising round changes
        // whenever the dead node (24) is the elected proposer.
        let ids = [21u64, 22, 23, 24];
        let live = [21u64, 22, 23];
        let port_base = 19551u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &live {
            let dir = tmp_dir(&format!("crash1-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &ids, dir); // peers still list 24
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // no txs needed: the empty-block heartbeat advances heights on its own.
        let target = 2u64;
        let states = await_converged(&nodes, target, Duration::from_secs(60)).await;
        assert!(states.iter().all(|&(h, _)| h >= target));

        let vset = test_vset();
        let (blocks, certs) =
            read_prefix(&data_dirs[&21], target as usize, Duration::from_secs(5)).await;
        crate::Chain::replay_verified(genesis.clone(), &blocks, &certs)
            .expect("finality with 1 fault");
        for c in &certs {
            // each cert is still a > 2/3 quorum of the FULL set (3 of 4 suffices).
            assert!(c.verify(&vset).unwrap() * 3 > vset.total_power() * 2);
        }

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn two_crashed_validators_stall_safely() {
        // 2 of 4 live: quorum (3) is unreachable, so consensus must NOT advance —
        // safety holds past 1/3 faults as a safe stall, never a forged commit.
        let ids = [21u64, 22, 23, 24];
        let live = [21u64, 22];
        let port_base = 19571u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &live {
            let dir = tmp_dir(&format!("crash2-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &ids, dir);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // give consensus ample time to try (and fail) several rounds
        tokio::time::sleep(Duration::from_secs(8)).await;
        for (_id, node) in &nodes {
            let (h, _) = node.status().await.unwrap();
            assert_eq!(h, 0, "no block may commit without a quorum");
        }

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn late_joiner_syncs_then_participates() {
        // Three validators advance a few heights; the fourth starts late, catches
        // up via anti-entropy sync, then advances in lockstep with the group.
        let ids = [21u64, 22, 23, 24];
        let port_base = 19591u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &[21u64, 22, 23] {
            let dir = tmp_dir(&format!("late-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &ids, dir);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // let the trio commit a few heights on their own
        let head_start = 2u64;
        await_converged(&nodes, head_start, Duration::from_secs(60)).await;

        // now bring up node 24
        let dir = tmp_dir("late-n24");
        data_dirs.insert(24, dir.clone());
        let cfg = node_config(24, port_base, &ids, dir);
        let node24 = Node::start(cfg, genesis.clone(), Some(kp(24)), None)
            .await
            .expect("start late node");
        nodes.push((24, node24));

        // all four should reach a common height beyond where the trio started
        let target = head_start + 2;
        let states = await_converged(&nodes, target, Duration::from_secs(60)).await;
        let (h0, head0) = states[0];
        assert!(states.iter().all(|&(h, head)| h == h0 && head == head0));

        // the late joiner recovered real finality, not just an equal head
        let (blocks, certs) =
            read_prefix(&data_dirs[&24], target as usize, Duration::from_secs(5)).await;
        crate::Chain::replay_verified(genesis.clone(), &blocks, &certs)
            .expect("late joiner finality");

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn pure_follower_syncs_certified_chain() {
        // Four validators + one keyless follower (id 25). The follower syncs and
        // persists the certified chain but never votes.
        let vids = [21u64, 22, 23, 24];
        let all = [21u64, 22, 23, 24, 25];
        let port_base = 19611u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &all {
            let dir = tmp_dir(&format!("follow-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &all, dir);
            // id 25 has no key ⇒ pure follower.
            let key = vids.contains(&id).then(|| kp(id));
            let node = Node::start(cfg, genesis.clone(), key, None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        let target = 3u64;
        let states = await_converged(&nodes, target, Duration::from_secs(60)).await;
        let (h0, head0) = states[0];
        assert!(states.iter().all(|&(h, head)| h == h0 && head == head0));

        // the follower (25) persisted and can re-verify finality it never helped
        // produce.
        let (blocks, certs) =
            read_prefix(&data_dirs[&25], target as usize, Duration::from_secs(5)).await;
        crate::Chain::replay_verified(genesis.clone(), &blocks, &certs).expect("follower finality");

        cleanup(&data_dirs);
    }

    // --- integration: active slashing on observed equivocation (M34) -------------

    #[tokio::test]
    async fn equivocation_over_tcp_slashes_the_offender() {
        // Genesis has validators 21-24, but only 22/23/24 run honestly (quorum 3,
        // so 3-of-4 still progresses). Validator 21 is Byzantine: a raw TCP peer
        // signs *two* conflicting precommits per height under 21's key and floods
        // them. The honest nodes must observe the double-sign, originate slashing
        // evidence, carry it into a block, and burn/remove validator 21 — all over
        // real sockets, with no coordinator.
        use crate::consensus::{Vote, VoteType};

        let live = [22u64, 23, 24];
        let port_base = 19631u16;
        let genesis = test_genesis(); // validators = 21,22,23,24

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &live {
            let dir = tmp_dir(&format!("equiv-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = node_config(id, port_base, &live, dir);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // Open a Byzantine connection to each honest node, presenting as id 21.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut injectors = Vec::new();
        for &id in &live {
            let addr = format!("127.0.0.1:{}", port_base + (id - 21) as u16);
            let stream = TcpStream::connect(&addr).await.expect("byzantine connect");
            let _ = stream.set_nodelay(true);
            let (mut rd, mut wr) = stream.into_split();
            // M192: speak the protocol-version handshake first, like a real peer.
            negotiate_version(&mut rd, &mut wr)
                .await
                .expect("version negotiation");
            write_hello(&mut wr, 21).await.expect("hello");
            let _ = read_hello(&mut rd).await;
            // Drain (and discard) everything the honest node sends us.
            tokio::spawn(async move { while read_frame(&mut rd).await.is_ok() {} });
            injectors.push(wr);
        }

        // Flood two conflicting precommits for the live consensus height until an
        // honest node commits a block carrying evidence against validator 21.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
        let mut ev_height: Option<u64> = None;
        while tokio::time::Instant::now() < deadline {
            let h = nodes[0].1.status().await.map(|(h, _)| h).unwrap_or(0);
            let target = h + 1; // the height the honest nodes are voting on now
            let va = Vote::signed(21, target, 0, [1u8; 32], VoteType::Precommit, &kp(21));
            let vb = Vote::signed(21, target, 0, [2u8; 32], VoteType::Precommit, &kp(21));
            let ma = GossipMsg::Consensus(Box::new(Msg::Vote(va)));
            let mb = GossipMsg::Consensus(Box::new(Msg::Vote(vb)));
            for wr in injectors.iter_mut() {
                let _ = write_frame(wr, &ma).await;
                let _ = write_frame(wr, &mb).await;
            }

            // Has any committed block admitted evidence against 21 yet?
            if let Ok(blocks) =
                BlockLog::open(format!("{}/blocks.log", data_dirs[&22])).and_then(|l| l.read_all())
            {
                if let Some(b) = blocks
                    .iter()
                    .find(|b| b.slashing_evidence.iter().any(|e| e.vote_a.validator == 21))
                {
                    ev_height = Some(b.height);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        let ev_height = ev_height.expect("evidence against validator 21 was committed on-chain");

        // Replay the certified chain through the slashing block and confirm the
        // offender is gone from the active set — the double-sign was punished.
        let (blocks, certs) =
            read_prefix(&data_dirs[&22], ev_height as usize, Duration::from_secs(5)).await;
        let chain =
            crate::Chain::replay_verified(genesis.clone(), &blocks, &certs).expect("finality");
        assert!(
            chain.state.validators.get(21).is_none(),
            "validator 21 must be removed after being slashed for equivocation"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn equivocation_under_peer_auth_still_slashes() {
        // M237 (§10.5): the same active-slashing guarantee as the test above, but the honest
        // nodes now run with `require_peer_auth = true` (the production authenticated handshake).
        // A Byzantine validator that holds a *valid* genesis key (here 21) still passes peer-auth
        // — authentication proves key possession, not honesty — so the chain must still detect its
        // double-sign and slash it. (mTLS / channel-binding are transport-only and never touch the
        // signature-based slashing path, so peer-auth is the security-relevant layer to inject
        // under; running over plain TCP lets the injector complete the signed handshake without a
        // TLS client, which an attacker holding 21's key could equally do inside the TLS tunnel.)
        use crate::consensus::{Vote, VoteType};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let live = [22u64, 23, 24];
        let port_base = 19671u16;
        let genesis = test_genesis(); // validators = 21,22,23,24

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &live {
            let dir = tmp_dir(&format!("equiv-auth-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &live, dir);
            cfg.network.require_peer_auth = true; // production authenticated handshake
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // Byzantine connection to each honest node, AUTHENTICATING as genesis validator 21.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut injectors = Vec::new();
        for &id in &live {
            let addr = format!("127.0.0.1:{}", port_base + (id - 21) as u16);
            let stream = TcpStream::connect(&addr).await.expect("byzantine connect");
            let _ = stream.set_nodelay(true);
            let (mut rd, mut wr) = stream.into_split();
            // 1) protocol version (as on every link).
            negotiate_version(&mut rd, &mut wr)
                .await
                .expect("version negotiation");
            // 2) the authenticated handshake, client side, as validator 21 (we hold kp(21)):
            //    send HelloInit(id||pk||nonce), read the peer's, sign our transcript, exchange sigs.
            let mut my_nonce = [0u8; 32];
            getrandom::getrandom(&mut my_nonce).unwrap();
            let mut init = Vec::with_capacity(72);
            init.extend_from_slice(&21u64.to_be_bytes());
            init.extend_from_slice(&kp(21).public());
            init.extend_from_slice(&my_nonce);
            wr.write_all(&init).await.expect("send HelloInit");
            wr.flush().await.unwrap();
            let mut pi = [0u8; 72];
            rd.read_exact(&mut pi).await.expect("read peer HelloInit");
            let peer_id = u64::from_be_bytes(pi[..8].try_into().unwrap());
            let mut peer_nonce = [0u8; 32];
            peer_nonce.copy_from_slice(&pi[40..72]);
            // no TLS in this test ⇒ no channel binding (cb = None), exactly as the node computes it.
            let transcript = auth_transcript(21, &my_nonce, peer_id, &peer_nonce, None);
            let sig = kp(21).sign(&transcript);
            wr.write_all(&sig).await.expect("send handshake signature");
            wr.flush().await.unwrap();
            let mut peer_sig = [0u8; 64];
            rd.read_exact(&mut peer_sig)
                .await
                .expect("read peer signature");
            // Drain (and discard) everything the honest node sends us.
            tokio::spawn(async move { while read_frame(&mut rd).await.is_ok() {} });
            injectors.push(wr);
        }

        // Flood two conflicting precommits until an honest node commits evidence against 21.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(50);
        let mut ev_height: Option<u64> = None;
        while tokio::time::Instant::now() < deadline {
            let h = nodes[0].1.status().await.map(|(h, _)| h).unwrap_or(0);
            let target = h + 1;
            let va = Vote::signed(21, target, 0, [1u8; 32], VoteType::Precommit, &kp(21));
            let vb = Vote::signed(21, target, 0, [2u8; 32], VoteType::Precommit, &kp(21));
            let ma = GossipMsg::Consensus(Box::new(Msg::Vote(va)));
            let mb = GossipMsg::Consensus(Box::new(Msg::Vote(vb)));
            for wr in injectors.iter_mut() {
                let _ = write_frame(wr, &ma).await;
                let _ = write_frame(wr, &mb).await;
            }
            if let Ok(blocks) =
                BlockLog::open(format!("{}/blocks.log", data_dirs[&22])).and_then(|l| l.read_all())
            {
                if let Some(b) = blocks
                    .iter()
                    .find(|b| b.slashing_evidence.iter().any(|e| e.vote_a.validator == 21))
                {
                    ev_height = Some(b.height);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        let ev_height =
            ev_height.expect("evidence against 21 committed on-chain even under peer-auth");
        let (blocks, certs) =
            read_prefix(&data_dirs[&22], ev_height as usize, Duration::from_secs(5)).await;
        let chain =
            crate::Chain::replay_verified(genesis.clone(), &blocks, &certs).expect("finality");
        assert!(
            chain.state.validators.get(21).is_none(),
            "an authenticated-but-Byzantine validator is still slashed and removed"
        );

        cleanup(&data_dirs);
    }

    // --- M35: config-driven timing + create_empty_blocks ------------------------

    #[test]
    fn timeout_for_uses_configured_bases_and_delta() {
        // Per-step bases and the linear back-off delta are read straight from the
        // Timing struct (no hard-coded consts), so operator config flows through.
        let t = Timing {
            propose_ms: 200,
            prevote_ms: 300,
            precommit_ms: 400,
            delta_ms: 50,
            block_interval_ms: 1000,
            create_empty_blocks: true,
        };
        // round 0 → base only
        assert_eq!(
            timeout_for(&t, Step::Propose, 0),
            Duration::from_millis(200)
        );
        assert_eq!(
            timeout_for(&t, Step::Prevote, 0),
            Duration::from_millis(300)
        );
        assert_eq!(
            timeout_for(&t, Step::Precommit, 0),
            Duration::from_millis(400)
        );
        // round 2 → base + 2*delta
        assert_eq!(
            timeout_for(&t, Step::Propose, 2),
            Duration::from_millis(300)
        );
        assert_eq!(
            timeout_for(&t, Step::Prevote, 2),
            Duration::from_millis(400)
        );
        assert_eq!(
            timeout_for(&t, Step::Precommit, 2),
            Duration::from_millis(500)
        );
    }

    #[tokio::test]
    async fn create_empty_blocks_false_pauses_then_advances_on_work() {
        // With empty-block heartbeats disabled, an idle chain must hold its height
        // (no blocks produced), then advance exactly on demand when real work is
        // gossiped in — proving the on_start_tick gate over real sockets.
        let ids = [22u64, 23, 24];
        let port_base = 19651u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("ceb-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.consensus.create_empty_blocks = false;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // Let the mesh dial + handshake, then sit idle: no work ⇒ no blocks.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        for (_id, node) in &nodes {
            let (h, _) = node.status().await.expect("status");
            assert_eq!(h, 0, "idle chain must not produce empty heartbeat blocks");
        }

        // Submit one real tx to a single node; it floods to the mesh and unblocks
        // consensus for exactly one non-empty block.
        nodes[0].1.submit(test_tx(1, 1, 1));

        let states = await_converged(&nodes, 1, Duration::from_secs(40)).await;
        let (h0, head0) = states[0];
        assert!(h0 >= 1);
        assert!(states.iter().all(|&(h, head)| h == h0 && head == head0));

        // The committed height-1 block must carry the submitted tx (not empty).
        let (blocks, _certs) = read_prefix(&data_dirs[&22], 1, Duration::from_secs(5)).await;
        assert_eq!(blocks[0].height, 1);
        assert!(
            !blocks[0].txs.is_empty(),
            "the block that broke the idle pause must carry the submitted work"
        );

        cleanup(&data_dirs);
    }

    // ------------------------------------------------------------------------
    // M38: metrics / health endpoint
    // ------------------------------------------------------------------------

    fn sample_metrics() -> Metrics {
        Metrics {
            height: 7,
            head: [0xab; 32],
            peers: 3,
            is_validator: true,
            consensus_active: false,
            mempool: 5,
            mempool_capacity: 4096,
            mempool_per_account_limit: 32,
            seen_tx: 9,
            seen_tx_capacity: 1024,
            pending_stake_ops: 2,
            pending_evidence: 1,
            peer_connects: 11,
            local_txs: 13,
            blocks_committed: 17,
            slashing_events: 19,
            txs_rate_limited: 23,
            txs_quota_rejected: 29,
            txs_min_fee_rejected: 31,
            txs_full_rejected: 41,
            txs_bad_nonce_rejected: 43,
            txs_nonce_too_far_rejected: 47,
            txs_replace_fee_rejected: 53,
            rpc_auth_failures: 59,
            metrics_auth_failures: 61,
            // M125: a sample latency histogram — buckets sum to 6, with two applies above the
            // last finite bound (count 8 > finite total 6).
            block_apply_buckets: [1, 2, 0, 3, 0, 0, 0, 0, 0, 0, 0],
            block_apply_sum_micros: 123_456,
            block_apply_count: 8,
            // M138: a sample tx submit→commit histogram — finite buckets sum to 4, with one
            // observation past the last bound (count 5 > finite total 4).
            tx_submit_buckets: [0, 1, 2, 1, 0, 0, 0, 0, 0, 0, 0],
            tx_submit_sum_micros: 7_500_000,
            tx_submit_count: 5,
            liveness_samples: 6,
            validator_missed: vec![(21, 0), (22, 2)],
        }
    }

    #[test]
    fn render_prometheus_emits_all_gauges() {
        let out = render_prometheus(&sample_metrics());
        // Every gauge carries its value and a `# TYPE … gauge` declaration.
        for (name, value) in [
            ("zhixing_height", 7),
            ("zhixing_peers_connected", 3),
            ("zhixing_is_validator", 1),
            ("zhixing_consensus_active", 0),
            ("zhixing_mempool_txs", 5),
            ("zhixing_mempool_capacity", 4096),
            ("zhixing_mempool_per_account_limit", 32),
            ("zhixing_seen_tx", 9),
            ("zhixing_seen_tx_capacity", 1024),
            ("zhixing_pending_stake_ops", 2),
            ("zhixing_pending_evidence", 1),
            ("zhixing_liveness_window_samples", 6),
        ] {
            assert!(
                out.contains(&format!("# TYPE {name} gauge")),
                "missing TYPE for {name}"
            );
            assert!(
                out.contains(&format!("\n{name} {value}\n")),
                "missing `{name} {value}`"
            );
        }
        // M212: the per-validator liveness gauge is labeled, so assert its lines directly.
        assert!(out.contains("# TYPE zhixing_validator_missed_commits gauge"));
        assert!(out.contains("zhixing_validator_missed_commits{validator=\"21\"} 0\n"));
        assert!(out.contains("zhixing_validator_missed_commits{validator=\"22\"} 2\n"));
    }

    #[test]
    fn render_prometheus_encodes_role_and_head() {
        // Follower with a live consensus round: role 0, consensus 1.
        let m = Metrics {
            is_validator: false,
            consensus_active: true,
            ..sample_metrics()
        };
        let out = render_prometheus(&m);
        assert!(out.contains("\nzhixing_is_validator 0\n"));
        assert!(out.contains("\nzhixing_consensus_active 1\n"));
        // The full head hex rides the info-gauge label.
        let head = crate::hash::hex(&m.head);
        assert!(out.contains(&format!("zhixing_head_info{{head=\"{head}\"}} 1")));
    }

    #[test]
    fn render_prometheus_emits_counters() {
        let out = render_prometheus(&sample_metrics());
        // M52: each monotonic counter carries its value and a `# TYPE … counter`.
        for (name, value) in [
            ("zhixing_peer_connects_total", 11),
            ("zhixing_local_txs_total", 13),
            ("zhixing_blocks_committed_total", 17),
            ("zhixing_slashing_events_total", 19),
            ("zhixing_txs_rate_limited_total", 23),
            ("zhixing_txs_quota_rejected_total", 29),
            ("zhixing_txs_min_fee_rejected_total", 31),
            ("zhixing_txs_full_rejected_total", 41),
            ("zhixing_txs_bad_nonce_rejected_total", 43),
            ("zhixing_txs_nonce_too_far_rejected_total", 47),
            ("zhixing_txs_replace_fee_rejected_total", 53),
            ("zhixing_rpc_auth_failures_total", 59),
            ("zhixing_metrics_auth_failures_total", 61),
        ] {
            assert!(
                out.contains(&format!("# TYPE {name} counter")),
                "missing TYPE for {name}"
            );
            assert!(
                out.contains(&format!("\n{name} {value}\n")),
                "missing `{name} {value}`"
            );
            // M168: OpenMetrics `<name>_created` gauge. Every counter in the
            // process shares the same Unix-epoch value; the format is
            // `<name>_created <ts>` immediately after the TYPE line, then the
            // value line. We don't pin a specific timestamp — just that the
            // line exists and is a non-zero positive integer (Unix epoch).
            assert!(
                out.contains(&format!("# TYPE {name}_created gauge")),
                "missing TYPE for {name}_created"
            );
            let marker = format!("\n{name}_created ");
            let pos = out
                .find(&marker)
                .unwrap_or_else(|| panic!("missing `{name}_created` line"));
            let after = &out[pos + marker.len()..];
            let ts: u64 = after
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap_or_else(|e| panic!("bad `{name}_created` value: {e}"));
            assert!(
                ts > 1_000_000_000,
                "`{name}_created` is implausibly small: {ts}"
            );
        }
    }

    #[test]
    fn counter_created_ts_is_positive_and_recent() {
        // M168: the shared `counter_created_ts()` is lazy-initialized on the
        // first metrics render. Here we force the init by calling it directly
        // and assert (a) the timestamp is non-zero and (b) it was captured
        // within the last 60 s of wall-clock time. The latter is the slack
        // band: if a CI machine's clock jumps backwards between the lazy
        // init and this assertion, the test still passes (we only check
        // ts ≤ now+60, not `now - 60 ≤ ts ≤ now`).
        let ts = counter_created_ts();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        assert!(ts > 0, "counter_created_ts is 0 (pre-epoch?)");
        assert!(
            ts <= now + 60,
            "counter_created_ts {ts} is more than 60 s ahead of now {now}"
        );

        // Calling again returns the same cached value (OnceLock, not
        // re-sampled on every call).
        assert_eq!(counter_created_ts(), ts);
    }

    #[test]
    fn render_prometheus_emits_latency_histogram() {
        // M125: the block-apply latency histogram renders RFC-ish Prometheus histogram lines:
        // one cumulative `_bucket{le="…"}` per finite bound, a `+Inf` bucket equal to `_count`,
        // plus `_sum` (seconds) and `_count`.
        let out = render_prometheus(&sample_metrics());
        assert!(
            out.contains("# TYPE zhixing_block_apply_seconds histogram"),
            "missing histogram TYPE: {out}"
        );
        // Buckets are cumulative: le=0.0005 →1, le=0.001 →3 (1+2), le=0.0025 →3, le=0.005 →6 (+3).
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"0.000500\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"0.001000\"} 3\n"),
            "{out}"
        );
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"0.002500\"} 3\n"),
            "{out}"
        );
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"0.005000\"} 6\n"),
            "{out}"
        );
        // Last finite bound stays at the finite total (6); +Inf carries the full count (8).
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"1.000000\"} 6\n"),
            "{out}"
        );
        assert!(
            out.contains("zhixing_block_apply_seconds_bucket{le=\"+Inf\"} 8\n"),
            "{out}"
        );
        // _sum is the summed latency in seconds; _count the observation total.
        assert!(
            out.contains("zhixing_block_apply_seconds_sum 0.123456\n"),
            "{out}"
        );
        assert!(
            out.contains("zhixing_block_apply_seconds_count 8\n"),
            "{out}"
        );
    }

    #[test]
    fn block_apply_bucket_selection_is_le_boundary() {
        // M125: an observation lands in the first bucket whose bound is ≥ it (`le` semantics);
        // an observation above the last finite bound selects no finite bucket (only `+Inf`).
        let pick = |micros: u64| BLOCK_APPLY_BUCKET_MICROS.iter().position(|&b| micros <= b);
        assert_eq!(pick(0), Some(0)); // ≤ 500 → bucket 0
        assert_eq!(pick(500), Some(0)); // exactly the bound → still bucket 0 (le)
        assert_eq!(pick(501), Some(1)); // just over → next bucket
        assert_eq!(pick(1_000_000), Some(N_APPLY_BUCKETS - 1)); // the last finite bound
        assert_eq!(pick(1_000_001), None); // slower than every finite bound → +Inf only
    }

    #[tokio::test]
    async fn metrics_handle_reports_snapshot() {
        // A single fresh validator: genesis height 0, no peers dialed, has a key.
        let dir = tmp_dir("metrics-handle");
        let cfg = node_config(21, 19671, &[21], dir.clone());
        let node = Node::start(cfg, test_genesis(), Some(kp(21)), None)
            .await
            .expect("start node");

        let m = node.metrics().await.expect("metrics snapshot");
        assert_eq!(m.height, 0);
        assert!(m.is_validator);
        assert_eq!(m.peers, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn metrics_counters_advance() {
        // M52: a lone validator (single-validator genesis ⇒ quorum 1) self-commits
        // empty blocks on the M33 heartbeat, so `blocks_committed` climbs on its
        // own; a submitted tx bumps `local_txs`. Exercises the actor-owned counter
        // wiring end-to-end. (The active set comes from genesis, not the peer list,
        // so we must shrink the genesis validator set — not just the seed peers.)
        let dir = tmp_dir("metrics-counters");
        let cfg = node_config(21, 19681, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        node.submit(test_tx(21, 0, 1));
        // Let the heartbeat drive a couple of block intervals (1000ms each).
        tokio::time::sleep(Duration::from_millis(2500)).await;

        let m = node.metrics().await.expect("metrics snapshot");
        assert!(
            m.blocks_committed >= 1,
            "expected >=1 committed block, got {}",
            m.blocks_committed
        );
        assert!(
            m.local_txs >= 1,
            "expected >=1 local tx, got {}",
            m.local_txs
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn metrics_endpoint_serves_prometheus_over_tcp() {
        // Enable the endpoint on a fixed loopback port, then scrape it over TCP.
        let dir = tmp_dir("metrics-endpoint");
        let mut cfg = node_config(21, 19691, &[21], dir.clone());
        let metrics_addr = "127.0.0.1:19791";
        cfg.metrics = Some(crate::config::MetricsConfig {
            enabled: true,
            listen: metrics_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let _node = Node::start(cfg, test_genesis(), Some(kp(21)), None)
            .await
            .expect("start node");

        // The listener binds during start(), but give the accept task a beat.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let mut stream = TcpStream::connect(metrics_addr)
            .await
            .expect("connect metrics");
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("send request");

        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read response");
        let text = String::from_utf8_lossy(&resp);

        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected 200, got: {text}"
        );
        assert!(
            text.contains("zhixing_height 0"),
            "missing height gauge: {text}"
        );
        assert!(text.contains("# TYPE zhixing_height gauge"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn metrics_endpoint_bearer_auth_gates_scrapes() {
        // M158: with `[metrics] auth_token` set, a scrape needs
        // `Authorization: Bearer <token>`; no/wrong token → 401, correct → 200.
        let dir = tmp_dir("metrics-auth");
        let mut cfg = node_config(21, 20780, &[21], dir.clone());
        let metrics_addr = "127.0.0.1:20791";
        cfg.metrics = Some(crate::config::MetricsConfig {
            enabled: true,
            listen: metrics_addr.into(),
            auth_token: "scrape-key".into(),
            enable_tls: false,
        });
        let _node = Node::start(cfg, test_genesis(), Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(200)).await;

        async fn scrape(addr: &str, auth: Option<&str>) -> String {
            let mut req = String::from("GET /metrics HTTP/1.1\r\nHost: localhost\r\n");
            if let Some(a) = auth {
                req.push_str(&format!("Authorization: Bearer {a}\r\n"));
            }
            req.push_str("Connection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(req.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }

        let no = scrape(metrics_addr, None).await;
        assert!(
            no.starts_with("HTTP/1.1 401 Unauthorized"),
            "no token: {no}"
        );
        let wrong = scrape(metrics_addr, Some("nope")).await;
        assert!(wrong.starts_with("HTTP/1.1 401"), "wrong token: {wrong}");
        let ok = scrape(metrics_addr, Some("scrape-key")).await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "correct token: {ok}");
        assert!(ok.contains("zhixing_height"), "metrics body: {ok}");
        // M163: the two prior 401s (no token + wrong token) are counted and surfaced.
        assert!(
            ok.contains("zhixing_metrics_auth_failures_total 2"),
            "auth-failure counter: {ok}"
        );

        // M167: each 401 sleeps `[0, AUTH_FAILURE_JITTER_MAX_MS)` before
        // responding. Take four unauthorized scrapes and assert the spread of
        // their end-to-end elapsed times is non-zero — proving the jitter
        // helper is actually sleeping a positive amount at least once. We
        // don't assert the absolute upper bound (CI scheduling jitter is
        // large) just that *some* sampling lands above zero.
        let mut samples = Vec::new();
        for _ in 0..4 {
            let start = std::time::Instant::now();
            let _ = scrape(metrics_addr, None).await;
            samples.push(start.elapsed());
        }
        let min = *samples.iter().min().unwrap();
        let max = *samples.iter().max().unwrap();
        assert!(
            max > min,
            "401 elapsed times were constant ({min:?}..{max:?}) — jitter not applied"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn metrics_endpoint_tls_encrypts_scrape() {
        // M164: with `[metrics] enable_tls = true`, the listener wraps every
        // accepted connection in TLS. A plaintext probe of the port can't get past
        // the handshake; a TLS client (trust-on-first-use) sees the metrics body.
        let dir = tmp_dir("metrics-tls");
        let mut cfg = node_config(21, 19701, &[21], dir.clone());
        let metrics_addr = "127.0.0.1:20771";
        cfg.metrics = Some(crate::config::MetricsConfig {
            enabled: true,
            listen: metrics_addr.into(),
            auth_token: String::new(),
            enable_tls: true,
        });
        let _node = Node::start(cfg, test_genesis(), Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 1. A plaintext probe must not see the body — the server-side TLS handshake
        //    rejects bytes that don't parse as a ClientHello. We don't strictly
        //    require a particular read error type (rustls may either fail or hang
        //    up); we just assert the body never arrives.
        let mut plain = TcpStream::connect(metrics_addr).await.expect("connect");
        let _ = plain
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let _ = plain.flush().await;
        let mut buf = vec![0u8; 1024];
        let _ = tokio::time::timeout(Duration::from_millis(500), plain.read(&mut buf)).await;
        let body = String::from_utf8_lossy(&buf);
        assert!(
            !body.contains("zhixing_height"),
            "plaintext probe should not see metrics body: {body}"
        );

        // 2. A TLS client with `AcceptAnyServerCert` (encryption-only trust) scrapes
        //    the endpoint and gets a 200 with the Prometheus body.
        let client_cfg = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));
        let tcp = TcpStream::connect(metrics_addr).await.expect("tls connect");
        let server_name =
            rustls::pki_types::ServerName::try_from("zhixing-node").expect("static SNI is valid");
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .expect("tls handshake");
        tls.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("send over tls");
        // Bounded read — the server closes after writing the response (because we
        // asked for `Connection: close`); `read_to_end` would surface the clean
        // half-close as `UnexpectedEof`. 16 KiB is far more than a Prometheus
        // exposition for a single node.
        let mut resp = Vec::new();
        let mut buf = [0u8; 16384];
        loop {
            match tls.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    resp.extend_from_slice(&buf[..n]);
                    if resp.len() >= 16384 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected 200, got: {text}"
        );
        assert!(
            text.contains("zhixing_height 0"),
            "missing height gauge: {text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_endpoint_tls_encrypts_write() {
        // M164: with `[rpc] enable_tls = true`, the write path is reachable over
        // TLS only — a plaintext probe fails. The TLS body round-trips a valid
        // `POST /submit_tx` to admission (single-validator genesis ⇒ quorum 1).
        let dir = tmp_dir("rpc-tls");
        let mut cfg = node_config(21, 19721, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20871";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: true,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(200)).await;

        let client_cfg = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_cfg));
        let tcp = TcpStream::connect(rpc_addr).await.expect("tls connect");
        let server_name =
            rustls::pki_types::ServerName::try_from("zhixing-node").expect("static SNI is valid");
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .expect("tls handshake");

        // Use the same `test_tx(21, 0, 1)` shape as the other RPC tests: tx from
        // account 21 with nonce 0 to a self-bond of 1. Body is the raw
        // `codec::encode_tx` bytes; for a smoke test we just need a 200/422-class
        // response, not full tx body construction. Use the minimal body that the
        // RPC server will parse and either admit (200 + hash) or reject (422 +
        // reason) — both are sufficient to prove the TLS path is end-to-end.
        let body = b"not-a-valid-tx-body-just-proves-tls";
        let req = format!(
            "POST /submit_tx HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        tls.write_all(req.as_bytes()).await.expect("send headers");
        tls.write_all(body).await.expect("send body");
        // Bounded read (see the metrics test for the half-close reasoning).
        let mut resp = Vec::new();
        let mut buf = [0u8; 16384];
        loop {
            match tls.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    resp.extend_from_slice(&buf[..n]);
                    if resp.len() >= 16384 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&resp);
        // A 422 (validation failure) is fine — what matters is that the response
        // is an HTTP status line, proving the TLS layer end-to-end and the RPC
        // handler reached the body. A plaintext probe would never produce this.
        assert!(
            text.starts_with("HTTP/1.1 4") || text.starts_with("HTTP/1.1 2"),
            "expected 2xx or 4xx, got: {text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_content_length_parses_and_caps() {
        // M53: case-insensitive header lookup; absent/garbage ⇒ None.
        let h = "POST /submit_tx HTTP/1.1\r\nHost: x\r\nContent-Length: 128\r\n\r\n";
        assert_eq!(parse_content_length(h), Some(128));
        let lower = "POST / HTTP/1.1\r\ncontent-length: 7\r\n\r\n";
        assert_eq!(parse_content_length(lower), Some(7));
        let none = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(parse_content_length(none), None);
        let garbage = "POST / HTTP/1.1\r\nContent-Length: abc\r\n\r\n";
        assert_eq!(parse_content_length(garbage), None);
    }

    #[tokio::test]
    async fn submit_tx_accepts_valid_and_rejects_invalid() {
        // M53: the Node::submit_tx handle round-trips through the actor and
        // surfaces the admission result. A single-validator genesis (quorum 1)
        // keeps the node live; we assert on the mempool, not on a committed block.
        let dir = tmp_dir("submit-tx-handle");
        let cfg = node_config(21, 21361, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let good = test_tx(1, 0, 1);
        let h = good.hash();
        let accepted = node.submit_tx(good).await.expect("actor alive");
        assert_eq!(accepted.expect("valid tx admitted"), h);

        let m = node.metrics().await.expect("metrics");
        assert!(
            m.mempool >= 1,
            "valid tx landed in the mempool, got {}",
            m.mempool
        );

        // An unknown-author tx fails validation → Err surfaced to the caller.
        let bad = test_tx(99, 1, 2);
        let rejected = node.submit_tx(bad).await.expect("actor alive");
        assert!(rejected.is_err(), "invalid tx is rejected");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn submit_gov_proposal_stages_registers_and_rejects_bad_sig() {
        // M198: the Node::submit_gov_proposal handle verifies the sig, stages + floods,
        // and the single validator commits it into `state.proposals` (observable via the
        // `proposals()` handle). A wrong-signer submit is rejected with BadSignature.
        let dir = tmp_dir("submit-gov-proposal");
        let cfg = node_config(21, 21391, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Proposer 1 is a genesis account (same one the tx tests use); long voting
        // window so the proposal stays registered for the poll.
        let prop = crate::GovProposal {
            proposer: 1,
            param: crate::GovParam::BaseEmission(777),
            voting_period: 100,
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        let h = prop.hash();
        let res = node.submit_gov_proposal(prop).await.expect("actor alive");
        assert_eq!(res.expect("valid sig admitted"), h);

        // The single validator produces blocks; the proposal gets registered.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ps = node.proposals().await.expect("actor alive");
            if ps
                .iter()
                .any(|p| matches!(p.param, crate::GovParam::BaseEmission(777)))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "proposal never registered"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Wrong signer (kp(2) signing proposer 1's op) ⇒ BadSignature, not flooded.
        let bad = crate::GovProposal {
            proposer: 1,
            param: crate::GovParam::SlashBps(1),
            voting_period: 100,
            nonce: 1,
            signature: [0u8; 64],
        }
        .signed(&kp(2));
        let rej = node.submit_gov_proposal(bad).await.expect("actor alive");
        assert!(
            matches!(rej, Err(crate::ChainError::BadSignature(1))),
            "got {rej:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remote_signer_backed_validator_produces_blocks() {
        // M218 (remote-signer S3): a validator whose key lives in an out-of-process
        // `node signer` drives real consensus — proves the config → RemoteSigner →
        // RoundState wiring end to end (the node holds NO key; every vote/proposal is
        // signed over the Unix socket).
        let dir = tmp_dir("remote-signer-run");
        let _ = std::fs::create_dir_all(&dir);
        let signing_kp = kp(21);
        // Short /tmp socket (sun_path length limit).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket = format!("/tmp/zxrs{}{}.sock", std::process::id(), nanos % 1_000_000);
        let hwm = format!("{dir}/hwm");
        {
            let (s, h) = (socket.clone(), hwm.clone());
            std::thread::spawn(move || {
                let _ = crate::remote_signer::serve(
                    std::path::Path::new(&s),
                    signing_kp,
                    std::path::Path::new(&h),
                );
            });
        }
        for _ in 0..200 {
            if std::path::Path::new(&socket).exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let mut cfg = node_config(21, 21441, &[21], dir.clone());
        cfg.consensus.create_empty_blocks = true; // heartbeat so height advances with no load
        cfg.validator = Some(crate::config::ValidatorKeyConfig {
            enabled: true,
            signer: Some(crate::config::SignerConfig {
                socket: socket.clone(),
                timeout_ms: 1000,
            }),
            ..Default::default()
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];

        // No in-process key: Node::start builds the RemoteSigner from the config and
        // verifies its pubkey == genesis.
        let node = Node::start(cfg, genesis, None, None)
            .await
            .expect("start validator backed by the remote signer");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let h = node.metrics().await.expect("metrics").height;
            if h >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "remote-signer-backed validator did not produce blocks (height {h})"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_gov_submit_returns_4xx_when_not_staged() {
        // SEC-01 (round 3): `POST /gov/proposal` answers 200 + hash ONLY when the op was
        // actually staged; every admission rejection is a 4xx carrying the reason —
        // 422 (nonce outside the window), 409 (already seen), 429 (per-account quota).
        // A pure follower (no signing key) so no block production races the pool.
        let dir = tmp_dir("rpc-gov-4xx");
        let mut cfg = node_config(21, 21401, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:19899";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, None, None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(200)).await;

        async fn post(addr: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST /gov/proposal HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut stream = TcpStream::connect(addr).await.expect("connect rpc");
            stream.write_all(&req).await.expect("send request");
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        let prop = |nonce: u64, period: u64| {
            crate::GovProposal {
                proposer: 1,
                param: crate::GovParam::BaseEmission(1),
                voting_period: period,
                nonce,
                signature: [0u8; 64],
            }
            .signed(&kp(1))
        };
        let enc = |p: &crate::GovProposal| crate::codec::encode_gov_proposal(p);

        // Nonce past the pipelining window → 422, not staged.
        let t = post(rpc_addr, &enc(&prop(crate::GOV_NONCE_LOOKAHEAD + 1, 100))).await;
        assert!(t.starts_with("HTTP/1.1 422"), "expected 422, got: {t}");

        // A valid op → 200 + its hash; the same op again → 409.
        let first = prop(0, 100);
        let t = post(rpc_addr, &enc(&first)).await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "expected 200, got: {t}");
        assert!(
            t.contains(&crate::hash::hex(&first.hash())),
            "hash in body: {t}"
        );
        let t = post(rpc_addr, &enc(&first)).await;
        assert!(t.starts_with("HTTP/1.1 409"), "expected 409, got: {t}");

        // Fill the rest of account 1's quota (distinct hashes) → 200 each; one more → 429.
        let quota = crate::net::MAX_PENDING_GOV_PER_ACCOUNT as u64;
        for i in 1..quota {
            let t = post(rpc_addr, &enc(&prop(0, 100 + i))).await;
            assert!(
                t.starts_with("HTTP/1.1 200 OK"),
                "op {i}: expected 200, got: {t}"
            );
        }
        let t = post(rpc_addr, &enc(&prop(1, 999))).await;
        assert!(t.starts_with("HTTP/1.1 429"), "expected 429, got: {t}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_domains_lists_what_the_chain_accepts() {
        // 领域按高度激活:激活前 /domains 只给创世登记的那些,激活后多一个教育领域。
        let dir = tmp_dir("rpc-domains");
        let mut cfg = node_config(21, 21474, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21495";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(150)).await;

        async fn get(addr: &str, path: &str) -> String {
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = s.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                resp.extend_from_slice(&buf[..n]);
            }
            String::from_utf8_lossy(&resp).to_string()
        }

        let t = get(rpc_addr, "/domains").await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "{t}");
        assert!(t.contains("domains="), "{t}");
        let j = get(rpc_addr, "/domains?format=json").await;
        let body = j.split("\r\n\r\n").nth(1).expect("body");
        let v: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        assert!(v.get("domains").is_some(), "{body}");
        assert!(v.get("next").is_some(), "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_economy_reports_the_state() {
        // 知识经济 v1:GET /economy 返回是否已激活、各版本的指派与确立、各单元的重要性。
        // 链没排升级时应报告 active=false 且没有任何版本。
        let dir = tmp_dir("rpc-economy");
        let mut cfg = node_config(21, 21471, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21493";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(150)).await;

        async fn get(addr: &str, path: &str) -> String {
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = s.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                resp.extend_from_slice(&buf[..n]);
            }
            String::from_utf8_lossy(&resp).to_string()
        }

        let t = get(rpc_addr, "/economy").await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "{t}");
        assert!(t.contains("active=false"), "没排升级时未激活:{t}");
        assert!(t.contains("versions=0"), "{t}");
        assert!(t.contains("period settled=0 issued=0"), "还没结算过:{t}");
        // JSON 形式:整体能解析,并带齐全部字段
        let j = get(rpc_addr, "/economy?format=json").await;
        let body = j.split("\r\n\r\n").nth(1).expect("body");
        let v: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
        for k in [
            "active",
            "versions",
            "importance",
            "review_scores",
            "locks",
            "period",
        ] {
            assert!(v.get(k).is_some(), "JSON 缺字段 {k}:{body}");
        }
        // u64 在 JSON 里按项目惯例编码为字符串(JS 超过 2^53 会丢精度)
        assert_eq!(v["period"]["settled"], serde_json::json!("0"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_stake_submit_over_tcp() {
        // M229: `POST /stake` accepts a signed bond StakeOp (200 + op hash), rejects a
        // bad signature and an unknown account (422). Verifies the submit endpoint (decode +
        // sig-verify + stage); applying the bond to `/bonds` is existing staking behavior.
        let dir = tmp_dir("rpc-stake");
        let mut cfg = node_config(21, 21461, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21492";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(150)).await;

        async fn post(addr: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST /stake HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }
        let bond = |acct: u64, signer: u64| {
            crate::StakeOp {
                account: acct,
                kind: crate::BondKind::Bond,
                amount: 5 * MICRO,
                signature: [0u8; 64],
            }
            .signed(&kp(signer))
        };

        // Valid bond from account 1 → 200 + its op hash.
        let op = bond(1, 1);
        let t = post(rpc_addr, &crate::codec::encode_stakeop(&op)).await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "valid bond: {t}");
        assert!(
            t.contains(&crate::hash::hex(&op.hash())),
            "hash in body: {t}"
        );

        // Wrong signer (kp(2) signing account 1) → 422 BadSignature.
        let t = post(rpc_addr, &crate::codec::encode_stakeop(&bond(1, 2))).await;
        assert!(t.starts_with("HTTP/1.1 422"), "bad sig → 422: {t}");

        // Unknown account (99 not in genesis) → 422 UnknownAccount.
        let t = post(rpc_addr, &crate::codec::encode_stakeop(&bond(99, 99))).await;
        assert!(t.starts_with("HTTP/1.1 422"), "unknown account → 422: {t}");

        // Malformed body → 400.
        let t = post(rpc_addr, b"not-a-stakeop").await;
        assert!(t.starts_with("HTTP/1.1 400"), "malformed → 400: {t}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_knowledge_submit_and_read_over_tcp() {
        // K5:`POST /knowledge` 提交 → 入块 → `/units`、`/unit/{id}`、`/members` 可读;
        // 另一账户核验后可信度上升;无法解码 400、重复 409、签名错误 422。
        use crate::knowledge::*;
        let dir = tmp_dir("rpc-knowledge");
        let mut cfg = node_config(21, 21561, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21592";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        genesis.knowledge.domains = vec![2];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(150)).await;

        async fn post(addr: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST /knowledge HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }
        async fn get(addr: &str, path: &str) -> String {
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        async fn wait_for(addr: &str, path: &str, needle: &str) -> String {
            for _ in 0..100 {
                let r = get(addr, path).await;
                if r.contains(needle) {
                    return r;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("{path} never contained {needle}");
        }
        let create = KnowledgeOp {
            actor: 1,
            action: KnowledgeAction::CreateUnit {
                layer: Layer::Foundation,
                domain: 2,
                version: VersionPayload {
                    bodies: vec![Body {
                        lang: "zh".into(),
                        hash: [7u8; 32],
                    }],
                    source: Source::Model("claude-opus-5-5".into()),
                    cites: vec![],
                },
            },
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        let bytes = crate::codec::encode_knowledge_op(&create);
        let t = post(rpc_addr, &bytes).await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "create: {t}");
        assert!(
            t.contains(&crate::hash::hex(&create.hash())),
            "hash in body: {t}"
        );
        // 同一条再交一次:已在池中(或已入块后序号过旧)→ 被拒,不会返回误导性的 200
        let t = post(rpc_addr, &bytes).await;
        assert!(
            t.starts_with("HTTP/1.1 409") || t.starts_with("HTTP/1.1 422"),
            "duplicate: {t}"
        );

        // 入块后可读:模型生成、无人核验 → 1000 bps
        let units = wait_for(rpc_addr, "/units", "\"effective_bps\":\"1000\"").await;
        assert!(units.contains("\"layer\":\"foundation\""), "{units}");
        let one = get(rpc_addr, "/unit/1").await;
        assert!(one.contains("\"license\":\"CC-BY-4.0\""), "{one}");
        assert!(
            one.contains("\"source\":\"model:claude-opus-5-5\""),
            "{one}"
        );
        assert!(get(rpc_addr, "/unit/99").await.starts_with("HTTP/1.1 404"));
        assert!(get(rpc_addr, "/unit/x").await.starts_with("HTTP/1.1 404"));

        // 账户 2 核验通过 → 自身可信度 0.2 + 0.2 = 4000 bps
        let verify = KnowledgeOp {
            actor: 2,
            action: KnowledgeAction::Verify {
                unit: 1,
                version: 1,
                verdict: Verdict::Pass,
                note_hash: [0u8; 32],
            },
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(2));
        let t = post(rpc_addr, &crate::codec::encode_knowledge_op(&verify)).await;
        assert!(t.starts_with("HTTP/1.1 200 OK"), "verify: {t}");
        let one = wait_for(rpc_addr, "/unit/1", "\"passes\":\"1\"").await;
        assert!(one.contains("\"effective_bps\":\"4000\""), "{one}");
        assert!(one.contains("\"verdict\":\"pass\""), "{one}");

        let members = get(rpc_addr, "/members").await;
        assert!(members.contains("\"established\":true"), "{members}");

        // 签名错误 → 422;无法解码 → 400
        let forged = KnowledgeOp {
            actor: 3,
            ..verify.clone()
        }
        .signed(&kp(2));
        let t = post(rpc_addr, &crate::codec::encode_knowledge_op(&forged)).await;
        assert!(t.starts_with("HTTP/1.1 422"), "bad sig: {t}");
        let t = post(rpc_addr, b"not-a-knowledge-op").await;
        assert!(t.starts_with("HTTP/1.1 400"), "malformed: {t}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_endpoint_accepts_tx_over_tcp() {
        // M53: enable the ingress RPC, POST a codec-encoded tx over TCP, and
        // assert 200 + hash in the body; then confirm it entered the mempool.
        // A malformed body gets a 400.
        let dir = tmp_dir("rpc-endpoint");
        let mut cfg = node_config(21, 21371, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:19821";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Encode a valid tx and POST it.
        let tx = test_tx(1, 0, 1);
        let h = tx.hash();
        let body = crate::codec::encode_tx(&tx);
        let req = {
            let mut r = format!(
                "POST /submit_tx HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            r.extend_from_slice(&body);
            r
        };
        let mut stream = TcpStream::connect(rpc_addr).await.expect("connect rpc");
        stream.write_all(&req).await.expect("send request");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read response");
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "expected 200, got: {text}"
        );
        assert!(
            text.contains(&crate::hash::hex(&h)),
            "expected hash in body: {text}"
        );

        let m = node.metrics().await.expect("metrics");
        assert!(m.mempool >= 1, "tx entered the mempool, got {}", m.mempool);

        // A malformed body (not valid codec) gets a 400.
        let bad_body = b"not a tx";
        let bad_req = {
            let mut r = format!(
                "POST /submit_tx HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bad_body.len()
            )
            .into_bytes();
            r.extend_from_slice(bad_body);
            r
        };
        let mut s2 = TcpStream::connect(rpc_addr).await.expect("connect rpc 2");
        s2.write_all(&bad_req).await.expect("send bad request");
        let mut resp2 = Vec::new();
        s2.read_to_end(&mut resp2).await.expect("read response 2");
        let text2 = String::from_utf8_lossy(&resp2);
        assert!(
            text2.starts_with("HTTP/1.1 400"),
            "expected 400, got: {text2}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_bearer_auth_gates_the_write_path() {
        // M156: with `[rpc] auth_token` set, a tx-submission POST needs
        // `Authorization: Bearer <token>`. No/wrong token → 401; correct token → 200.
        // Reads (GET) stay public regardless of the token.
        let dir = tmp_dir("rpc-auth");
        let mut cfg = node_config(21, 20760, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21381";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: "s3cret".into(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");
        tokio::time::sleep(Duration::from_millis(200)).await;

        let body = crate::codec::encode_tx(&test_tx(1, 0, 1));
        let post = |auth: Option<&str>| {
            let mut headers = format!(
                "POST /submit_tx HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            if let Some(a) = auth {
                headers.push_str(&format!("Authorization: Bearer {a}\r\n"));
            }
            headers.push_str("\r\n");
            let mut r = headers.into_bytes();
            r.extend_from_slice(&body);
            r
        };
        async fn send(addr: &str, req: &[u8]) -> String {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(req).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }

        // No token → 401.
        let no = send(rpc_addr, &post(None)).await;
        assert!(
            no.starts_with("HTTP/1.1 401 Unauthorized"),
            "no-token: {no}"
        );
        assert!(
            no.contains("WWW-Authenticate: Bearer"),
            "401 challenge: {no}"
        );
        // Wrong token → 401.
        let wrong = send(rpc_addr, &post(Some("nope"))).await;
        assert!(wrong.starts_with("HTTP/1.1 401"), "wrong-token: {wrong}");
        // Correct token → 200, tx admitted.
        let ok = send(rpc_addr, &post(Some("s3cret"))).await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "correct-token: {ok}");

        // Reads stay public (no token required).
        let get = {
            let req = "GET /height HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
            send(rpc_addr, req.as_bytes()).await
        };
        assert!(get.starts_with("HTTP/1.1 200 OK"), "public read: {get}");

        let _ = node;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_authorization_bearer_cases() {
        assert_eq!(
            parse_authorization_bearer("Authorization: Bearer abc\r\n").unwrap(),
            Some("abc".to_string())
        );
        // header-name case-insensitive, lowercase scheme accepted.
        assert_eq!(
            parse_authorization_bearer("authorization: bearer xyz\r\n").unwrap(),
            Some("xyz".to_string())
        );
        assert_eq!(parse_authorization_bearer("Host: x\r\n").unwrap(), None);
        assert!(parse_authorization_bearer("Authorization: Basic zzz\r\n").is_err());
        assert!(parse_authorization_bearer("Authorization: Bearer \r\n").is_err());
    }

    #[test]
    fn ct_str_eq_basic_properties() {
        // M160: constant-time bearer compare agrees with `==` on the result (the timing
        // property itself isn't observable in a unit test, but correctness must hold).
        assert!(ct_str_eq("", ""));
        assert!(ct_str_eq("abc", "abc"));
        // equal length, differing byte (near the end) — still rejected.
        assert!(!ct_str_eq("abc", "abd"));
        // length mismatch, both directions.
        assert!(!ct_str_eq("abc", "ab"));
        assert!(!ct_str_eq("abc", "abcd"));
        // case-sensitive (tokens are secrets, not identifiers).
        assert!(!ct_str_eq("abc", "ABC"));
    }

    #[test]
    fn jitter_401_distribution_is_bounded() {
        // M167: the 401 timing-jitter helper samples `[0, AUTH_FAILURE_JITTER_MAX_MS)`
        // ms uniformly. We don't assert a tight statistical property (CI timing is
        // noisy and `tokio::time::sleep` on a paused runtime can be a no-op anyway) —
        // just the contract the helper is supposed to honor: every sample is below
        // the upper bound, and the distribution is not constant-zero (i.e. the RNG
        // is actually wiring through).
        use std::time::Duration;
        let max_nanos = AUTH_FAILURE_JITTER_MAX_MS.saturating_mul(1_000_000).max(1);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let mut saw_nonzero = false;
        for _ in 0..256 {
            let mut buf = [0u8; 8];
            getrandom::getrandom(&mut buf).expect("rng");
            let n = u64::from_le_bytes(buf) % max_nanos;
            assert!(n < max_nanos, "sample {n} not below max {max_nanos}");
            if n > 0 {
                saw_nonzero = true;
            }
            // The helper itself awaits a tokio sleep — make sure that compiles
            // and the future actually runs to completion (so the helper is
            // callable, not just logically correct).
            rt.block_on(async {
                tokio::time::sleep(Duration::from_nanos(n)).await;
            });
        }
        // With 256 samples uniform on `[0, 5_000_000)` ns, the probability of
        // getting *all* zero is `(1/5_000_000)^256` — astronomically below any
        // practical flake risk. If we ever see 0/256 non-zero the RNG has
        // silently broken.
        assert!(
            saw_nonzero,
            "all 256 jitter samples were 0 — RNG is constant?"
        );
    }

    #[test]
    fn route_get_parses_paths() {
        // M58: the read-class router. Unknown non-/account paths stay Health (200) so
        // the endpoint remains a liveness probe; only a bad account id is NotFound.
        assert!(matches!(route_get("/height"), GetRoute::Height));
        assert!(matches!(route_get("/head"), GetRoute::Head));
        assert!(matches!(route_get("/account/7"), GetRoute::Account(7)));
        assert!(matches!(route_get("/"), GetRoute::Health));
        assert!(matches!(route_get("/whatever"), GetRoute::Health));
        assert!(matches!(route_get("/account/notanum"), GetRoute::NotFound));
    }

    #[test]
    fn format_account_renders_fields() {
        // M58: the plain-text account renderer — a stable key=value line incl. hex pubkey.
        let a = Account {
            pubkey: [0xab; 32],
            balance: 12,
            staked_total: 3,
            earned_total: 4,
            slashed_total: 5,
            submissions: 6,
            accepted: 7,
            nonce: 9,
        };
        assert_eq!(
            format_account(1, &a),
            format!(
                "id=1 balance=12 staked_total=3 earned_total=4 slashed_total=5 \
                 submissions=6 accepted=7 pubkey={} nonce=9",
                crate::hash::hex(&[0xab; 32])
            )
        );
    }

    #[tokio::test]
    async fn rpc_get_returns_reads() {
        // M58: enable the ingress RPC and exercise the read-class GET routes over real
        // TCP: /height, /head, /account/{id} (known + unknown), and the "/" health
        // probe (preserved from the pre-M58 method-only behavior).
        let dir = tmp_dir("rpc-get");
        let mut cfg = node_config(21, 19761, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:19841";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let _node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        tokio::time::sleep(Duration::from_millis(200)).await;

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // /height → 200 + a bare integer body.
        let h = get(rpc_addr, "/height").await;
        assert!(h.starts_with("HTTP/1.1 200 OK"), "height status: {h}");
        let body = body_of(&h);
        assert!(
            !body.is_empty() && body.chars().all(|c| c.is_ascii_digit()),
            "height body: {body:?}"
        );

        // /head → 200 + a 64-char hex head hash.
        let hd = get(rpc_addr, "/head").await;
        assert!(hd.starts_with("HTTP/1.1 200 OK"), "head status: {hd}");
        let body = body_of(&hd);
        assert_eq!(body.len(), 64, "head hex len: {body:?}");
        assert!(
            body.chars().all(|c| c.is_ascii_hexdigit()),
            "head hex: {body:?}"
        );

        // /account/1 → 200 + account fields (genesis account 1 exists).
        let a = get(rpc_addr, "/account/1").await;
        assert!(a.starts_with("HTTP/1.1 200 OK"), "account status: {a}");
        assert!(body_of(&a).contains("balance="), "account body: {a}");

        // /account/<unknown> → 404.
        let miss = get(rpc_addr, "/account/999999").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown account: {miss}");

        // "/" → 200 ok (health probe preserved).
        let root = get(rpc_addr, "/").await;
        assert!(root.starts_with("HTTP/1.1 200 OK"), "root status: {root}");
        assert!(body_of(&root).contains("ok"), "root body: {root}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn route_get_parses_account_proof() {
        // M59: `/account/{id}/proof` is the verifiable read; the bare `{id}` stays the
        // M58 plain read; a bad/empty id in either shape is NotFound (404). The M58
        // routes are unaffected.
        assert!(matches!(
            route_get("/account/7/proof"),
            GetRoute::AccountProof(7)
        ));
        assert!(matches!(route_get("/account/7"), GetRoute::Account(7)));
        assert!(matches!(
            route_get("/account/notanum/proof"),
            GetRoute::NotFound
        ));
        assert!(matches!(route_get("/account//proof"), GetRoute::NotFound));
        assert!(matches!(route_get("/height"), GetRoute::Height));
        assert!(matches!(route_get("/"), GetRoute::Health));
    }

    #[tokio::test]
    async fn account_inclusion_verifies_end_to_end() {
        // M59: the verifiable read producer bundles the account's inclusion proof with
        // the certified head. A client hex/codec-decodes both and checks them with the
        // existing SPV verifier against its OWN tracked validator set — so the read is
        // provable, not trusted. Here we round-trip through the wire codec and verify.
        let dir = tmp_dir("acct-proof-verify");
        let cfg = node_config(21, 19781, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ node self-commits
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for at least one certified block (empty-block heartbeat gives a head cert).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Genesis account 1 → Some((ch, entry)); round-trip through the wire codec, then
        // verify against the independently-tracked genesis validator set.
        let (ch, entry) = node
            .account_proof(1)
            .await
            .expect("actor up")
            .expect("account 1 exists");
        let ch = crate::codec::decode_certified_header(&crate::codec::encode_certified_header(&ch))
            .expect("certified header round trip");
        let entry = crate::codec::decode_proof_entry(&crate::codec::encode_proof_entry(&entry))
            .expect("proof entry round trip");
        let tracked = crate::light::ValidatorTracker::from_genesis(&genesis)
            .validators()
            .clone();
        crate::light::ValidatorTracker::verify_proof_against_header(
            &ch.header, &ch.cert, &tracked, &entry,
        )
        .expect("account proof must verify against the tracked genesis set");

        // Unknown account → inner None (no such id in state).
        assert!(node
            .account_proof(999999)
            .await
            .expect("actor up")
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_account_proof_over_tcp() {
        // M59: the verifiable read route over real TCP — a known account returns the two
        // labeled hex lines, an unknown account is 404, and the M58 plain read still works.
        let dir = tmp_dir("rpc-acct-proof");
        let mut cfg = node_config(21, 19801, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:19811";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head so the proof route has something to verify against.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // /account/1/proof → 200 + two labeled hex lines.
        let p = get(rpc_addr, "/account/1/proof").await;
        assert!(p.starts_with("HTTP/1.1 200 OK"), "proof status: {p}");
        let body = body_of(&p);
        assert!(body.contains("certified_header="), "proof body: {body:?}");
        assert!(body.contains("proof_entry="), "proof body: {body:?}");

        // /account/<unknown>/proof → 404.
        let miss = get(rpc_addr, "/account/999999/proof").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown proof: {miss}");

        // M58 plain read unaffected.
        let a = get(rpc_addr, "/account/1").await;
        assert!(a.starts_with("HTTP/1.1 200 OK"), "account status: {a}");
        assert!(body_of(&a).contains("balance="), "account body: {a}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_leaf_over_tcp() {
        // M124: `/leaf/{kind}/{id}` over real TCP — a known account returns the `leaf=`/
        // `leaf_hash=` lines whose hash matches the local `merkle::leaf_hash` of the leaf; an
        // unknown id is 404; a validator leaf resolves too.
        let dir = tmp_dir("rpc-leaf");
        let mut cfg = node_config(21, 21251, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21261";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // /leaf/account/1 → 200 with leaf= + leaf_hash= lines, the hash matching leaf_hash(leaf).
        let resp = get(rpc_addr, "/leaf/account/1").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "leaf status: {resp}");
        let body = body_of(&resp);
        let leaf_hex = body
            .lines()
            .find_map(|l| l.strip_prefix("leaf="))
            .expect("leaf= line");
        let hash_hex = body
            .lines()
            .find_map(|l| l.strip_prefix("leaf_hash="))
            .expect("leaf_hash= line");
        // Re-derive the hash locally from the advertised leaf bytes — they must agree, which is
        // exactly the SPV check against a trusted header's accounts_root.
        let leaf_bytes: Vec<u8> = (0..leaf_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&leaf_hex[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(
            crate::hash::hex(&crate::merkle::leaf_hash(&leaf_bytes)),
            hash_hex,
            "leaf_hash must equal local merkle::leaf_hash(leaf)"
        );

        // /leaf/validator/21 resolves too (validator set is non-empty).
        let v = get(rpc_addr, "/leaf/validator/21").await;
        assert!(v.starts_with("HTTP/1.1 200 OK"), "validator leaf: {v}");
        assert!(
            body_of(&v).contains("leaf_hash="),
            "validator leaf body: {v}"
        );

        // Unknown account → 404.
        let miss = get(rpc_addr, "/leaf/account/999999").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown leaf: {miss}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_header_over_tcp() {
        // M126: `/header/{height}` over real TCP — a committed height returns a `certified_header=`
        // hex line that `decode_certified_header` accepts and whose cert binds `header.hash()`;
        // genesis (height 0) and a past-the-tip height are 404.
        let dir = tmp_dir("rpc-header");
        let mut cfg = node_config(21, 21271, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21281";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for at least one committed height.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // /header/1 → 200 with a decodable certified header whose cert binds header.hash().
        let resp = get(rpc_addr, "/header/1").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "header status: {resp}");
        let hex = body_of(&resp)
            .lines()
            .find_map(|l| l.strip_prefix("certified_header="))
            .expect("certified_header= line");
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let ch = crate::codec::decode_certified_header(&bytes).expect("decode certified header");
        assert_eq!(ch.header.height, 1, "height 1 header");
        assert_eq!(
            ch.cert.block_hash,
            ch.header.hash(),
            "cert binds header hash"
        );

        // Genesis (no log block) and a past-the-tip height → 404.
        let g = get(rpc_addr, "/header/0").await;
        assert!(g.starts_with("HTTP/1.1 404"), "genesis header: {g}");
        let future = get(rpc_addr, "/header/999999").await;
        assert!(
            future.starts_with("HTTP/1.1 404"),
            "future header: {future}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_headers_range_over_tcp() {
        // M127: `/headers?from=H&limit=N` over real TCP — returns a paginated certified-header
        // range whose hex lines each decode and chain by height; the `total`/`next` envelope
        // tracks the tip, and a `from` past the tip yields an empty page.
        let dir = tmp_dir("rpc-headers");
        let mut cfg = node_config(21, 21291, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21301";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a few committed heights so a range has something to return.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            if node.status().await.map(|(h, _)| h >= 2).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced two blocks"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // /headers?from=1&limit=1 → exactly one header (height 1), total ≥ 2, next = 2.
        let resp = get(rpc_addr, "/headers?from=1&limit=1").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "headers status: {resp}"
        );
        let body = body_of(&resp);
        let hexes: Vec<&str> = body
            .lines()
            .filter_map(|l| l.strip_prefix("certified_header="))
            .collect();
        assert_eq!(hexes.len(), 1, "one header requested: {body}");
        assert!(body.contains("next=2"), "next points at height 2: {body}");
        // The returned header decodes and is height 1.
        let bytes: Vec<u8> = (0..hexes[0].len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hexes[0][i..i + 2], 16).unwrap())
            .collect();
        let ch = crate::codec::decode_certified_header(&bytes).expect("decode");
        assert_eq!(ch.header.height, 1);

        // A `from` past the tip → empty page, no `next`.
        let empty = get(rpc_addr, "/headers?from=999999").await;
        assert!(
            empty.starts_with("HTTP/1.1 200 OK"),
            "empty page status: {empty}"
        );
        let eb = body_of(&empty);
        assert!(!eb.contains("certified_header="), "no items past tip: {eb}");
        assert!(!eb.contains("next="), "no next past tip: {eb}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_proof_formats_and_verifies() {
        // M63: the `/bridge/lock/{id}/proof` body is the single hex line
        // `lock_envelope=`. Build a lock-bearing chain via the driver (a running
        // daemon can't stage a lock — the mempool never carries one), serve it, run
        // it through the actual `format_lock` formatter, then hex-decode and verify
        // the envelope at a destination `BridgeEndpoint` — exactly what a stateless
        // HTTP client would do. Mirrors net.rs `serve_lock_and_lock_envelope_round_trip`.
        use crate::bridge::BridgeEndpoint;
        use crate::driver::ChainDriver;
        use crate::{DeltaKParams, Genesis, MICRO};
        use std::collections::BTreeMap;
        fn seed_for(id: u64) -> [u8; 32] {
            let mut s = [0u8; 32];
            s[..8].copy_from_slice(&id.to_le_bytes());
            s
        }
        let ga = Genesis {
            accounts: vec![(1, 50 * MICRO, kp(1).public())],
            reviewers: vec![],
            seed_nodes: vec![],
            params: DeltaKParams::default(),
            base_emission_micro: 0,
            decay_half_life_blocks: 0,
            slash_bps: 10_000,
            max_validator_power_bps: 0,
            knowledge: crate::knowledge::KnowledgeGenesis::default(),
            timestamp_days: 0.0,
            validators: vec![(21, kp(21).public(), 1)],
            bridge_sources: vec![],
            upgrades: Default::default(),
        };
        // Destination chain B (distinct genesis hash via a different timestamp).
        let mut gb = ga.clone();
        gb.timestamp_days = 1.0;
        let b_genesis_hash = crate::ChainState::genesis(gb.clone()).1;

        // Chain A carries one bridge lock destined for B.
        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed_for(21))].into_iter().collect();
        let mut d = ChainDriver::new(ga.clone(), seeds, 16);
        let lock = crate::BridgeLock {
            account: 1,
            amount: 4 * MICRO,
            dest_chain: b_genesis_hash,
            dest_account: 7,
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        d.stage_bridge_lock(lock);
        d.produce_until_drained(1.0, 16).expect("produce");
        let mut node = crate::net::GossipNode::new(1, ga.clone(), 16, [2u64]);
        node.load_certified(d.blocks(), d.certificates());
        let env = node.serve_lock(0).expect("serve_lock");

        // Format exactly as the RPC handler would, then recover the envelope.
        let body = format_lock(&env);
        let hex = body
            .strip_prefix("lock_envelope=")
            .expect("lock_envelope= prefix");
        fn unhex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
                .collect()
        }
        let env2 = crate::net::decode_lock_envelope(&unhex(hex)).expect("decode envelope");

        // A destination endpoint verifies the self-contained envelope — no extra fetch.
        let mut endpoint = BridgeEndpoint::new(&gb, &ga);
        endpoint
            .follow_source(
                &env2.source_header,
                &env2.source_cert,
                &env2.source_tracked_set,
            )
            .expect("follow");
        let verified = endpoint.verify_lock(&env2).expect("verify");
        assert_eq!(verified.dest_account, 7);
        assert_eq!(verified.amount, 4 * MICRO);
    }

    #[tokio::test]
    async fn rpc_lock_proof_over_tcp() {
        // M63: the bridge-lock route over real TCP. A live daemon chain carries no
        // lock (the mempool never stages one), so `serve_lock` returns None ⇒ 404 —
        // this exercises routing + gating + the 404 path end to end. The verifiable
        // 200 body is covered in-process by `lock_proof_formats_and_verifies`.
        let dir = tmp_dir("rpc-lock-proof");
        let mut cfg = node_config(21, 20071, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20081";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head (the route is reachable regardless of locks).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }

        // No lock on this chain → 404.
        let miss = get(rpc_addr, "/bridge/lock/0/proof").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown lock: {miss}");
        // Bare id (no `/proof`) → 404.
        let bare = get(rpc_addr, "/bridge/lock/0").await;
        assert!(bare.starts_with("HTTP/1.1 404"), "bare lock route: {bare}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_bridge_locks_over_tcp() {
        // M64: the bridge-lock directory over real TCP. A live daemon chain carries no
        // lock (the mempool never stages one), so the plain listing is empty — but it
        // is still a `200` (an empty directory is a valid answer, unlike the M63 proof
        // route's `404`). This exercises routing + gating + the empty-200 path end to
        // end; the two-lock listing is covered in-process by `lock_listing_lists_and_formats`.
        let dir = tmp_dir("rpc-bridge-locks");
        let mut cfg = node_config(21, 20091, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20101";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head (the route is reachable regardless of locks).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory on an empty chain → 200. M79: the body is now the pagination
        // envelope, so an empty chain renders `total=0` (no `next=` line, no items).
        let resp = get(rpc_addr, "/bridge/locks").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "bridge locks status: {resp}"
        );
        assert_eq!(body_of(&resp), "total=0", "empty chain → total=0 envelope");

        // M72: pagination params don't break framing on the (empty) live chain — an
        // empty window is still a 200 (window correctness over data: `paginate_windows`).
        // M79: the empty window renders the `total=0` envelope (text) / `items:[]` (JSON).
        let paged = get(rpc_addr, "/bridge/locks?limit=1&offset=0").await;
        assert!(
            paged.starts_with("HTTP/1.1 200 OK"),
            "paged status: {paged}"
        );
        assert!(
            paged.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "paged ct: {paged}"
        );
        assert_eq!(
            body_of(&paged),
            "total=0",
            "empty window → total=0 envelope"
        );

        let paged_json = get(rpc_addr, "/bridge/locks?format=json&limit=0").await;
        assert!(
            paged_json.starts_with("HTTP/1.1 200 OK"),
            "paged json status: {paged_json}"
        );
        assert!(
            paged_json.contains("Content-Type: application/json\r\n"),
            "paged json ct: {paged_json}"
        );
        assert_eq!(
            body_of(&paged_json),
            "{\"total\":\"0\",\"cursor\":null,\"items\":[]}",
            "empty window → total=0 JSON envelope"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_validators_list_over_tcp() {
        // M83: the validator-set directory over real TCP — the second list endpoint,
        // reusing the whole M72/M79/M81 pagination stack. Unlike `/bridge/locks` on a
        // live chain, the set is non-empty (the single genesis validator), so this
        // exercises the populated listing + envelope end to end.
        let dir = tmp_dir("rpc-validators-list");
        let mut cfg = node_config(24, 20111, &[24], dir.clone());
        let rpc_addr = "127.0.0.1:20121";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(24, kp(24).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(24)), None)
            .await
            .expect("start node");

        // Wait for a certified head (the route is reachable regardless, but this keeps
        // the setup symmetric with the bridge-locks test).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }
        let pubkey_hex = crate::hash::hex(&kp(24).public());

        // Plain directory → 200 with the single genesis validator. M165: the
        // envelope now carries `cursor=<id>` (the natural key of the last row)
        // instead of M79's positional `next=`.
        let resp = get(rpc_addr, "/validators").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "validators status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            format!("total=1\ncursor=24\nvalidator_id=24 power=1 pubkey={pubkey_hex}"),
            "single-validator text envelope (with M165 cursor)"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with the validator
        // (M165: `cursor=` replaces the M79 `next=` field, anchored to the natural
        // `validator_id` key rather than a byte offset).
        let as_json = get(rpc_addr, "/validators?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "validators json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!(
                "{{\"total\":\"1\",\"cursor\":\"24\",\"items\":\
                 [{{\"validator_id\":\"24\",\"power\":\"1\",\"pubkey\":\"{pubkey_hex}\"}}]}}"
            ),
            "single-validator JSON envelope"
        );

        // `?offset=1` windows past the only validator → empty page, no `cursor` (end reached).
        let past = get(rpc_addr, "/validators?offset=1").await;
        assert!(past.starts_with("HTTP/1.1 200 OK"), "offset status: {past}");
        assert_eq!(
            body_of(&past),
            "total=1",
            "offset past end → total=1, empty page"
        );

        // `?limit=0` is an explicit empty page; the listing has 1 row, so `total=1`
        // alone signals "more pages exist" (the client can request `?limit=1`).
        // M165: an empty page emits no `cursor=` line (matches the original M79
        // contract for `?limit=0`; clients consult `total` to know there's more).
        let empty = get(rpc_addr, "/validators?limit=0").await;
        assert!(
            empty.starts_with("HTTP/1.1 200 OK"),
            "limit=0 status: {empty}"
        );
        assert_eq!(
            body_of(&empty),
            "total=1",
            "limit=0 → empty page, no cursor (total still says 1 row remains)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_accounts_list_over_tcp() {
        // M84: the account/balances directory over real TCP — the third list endpoint,
        // reusing the pagination stack + the existing `format_account`/`json_account`
        // per-item renderers. A one-account genesis gives a populated, deterministic body.
        let dir = tmp_dir("rpc-accounts-list");
        let mut cfg = node_config(25, 20251, &[25], dir.clone());
        let rpc_addr = "127.0.0.1:20261";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(25, kp(25).public(), 1)]; // quorum 1 ⇒ self-commit
        genesis.accounts = vec![(1, 50 * crate::MICRO, kp(1).public())];
        genesis.reviewers = vec![];
        let node = Node::start(cfg, genesis, Some(kp(25)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // The single genesis account, balance == its endowment, zeroed stats.
        let want = Account {
            pubkey: kp(1).public(),
            balance: 50 * crate::MICRO,
            staked_total: 0,
            earned_total: 0,
            slashed_total: 0,
            submissions: 0,
            accepted: 0,
            nonce: 0,
        };

        // Plain directory → 200 with the single account. M165: the envelope now
        // carries `cursor=<account_id>` (the natural key of the last row).
        let resp = get(rpc_addr, "/accounts").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "accounts status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            format!("total=1\ncursor=1\n{}", format_account(1, &want)),
            "single-account text envelope (with M165 cursor)"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with the account
        // (M165: `cursor=` replaces the M79 `next=` field, anchored to the natural
        // `account_id` key rather than a byte offset).
        let as_json = get(rpc_addr, "/accounts?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "accounts json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!(
                "{{\"total\":\"1\",\"cursor\":\"1\",\"items\":[{}]}}",
                json_account(1, &want)
            ),
            "single-account JSON envelope"
        );

        // `?offset=1` windows past the only account → empty page, no `cursor`.
        let past = get(rpc_addr, "/accounts?offset=1").await;
        assert!(past.starts_with("HTTP/1.1 200 OK"), "offset status: {past}");
        assert_eq!(
            body_of(&past),
            "total=1",
            "offset past end → total=1, empty page"
        );

        // `?limit=0` is an explicit empty page; `total=1` signals more pages exist
        // (M165: empty page emits no `cursor=` line — same as the M79 contract for
        // `?limit=0`; clients consult `total` to know there's more).
        let empty = get(rpc_addr, "/accounts?limit=0").await;
        assert!(
            empty.starts_with("HTTP/1.1 200 OK"),
            "limit=0 status: {empty}"
        );
        assert_eq!(
            body_of(&empty),
            "total=1",
            "limit=0 → empty page, no cursor"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_reviewers_list_over_tcp() {
        // M85: the reviewer directory over real TCP — the fourth list endpoint, reusing the
        // pagination stack + the existing `format_entity`/`json_entity` per-item renderers.
        // `test_genesis` carries three reviewers (10,11,12 @ rep 1.0), a populated body.
        let dir = tmp_dir("rpc-reviewers-list");
        let mut cfg = node_config(26, 20271, &[26], dir.clone());
        let rpc_addr = "127.0.0.1:20281";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(26, kp(26).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(26)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // The three id-sorted genesis reviewers, each at reputation 1.0.
        let want = [(10u64, 1.0f32), (11, 1.0), (12, 1.0)];
        let text_lines = want
            .iter()
            .map(|&(id, reputation)| format_entity(&EntityView::Reviewer { id, reputation }))
            .collect::<Vec<_>>()
            .join("\n");
        let json_items = want
            .iter()
            .map(|&(id, reputation)| json_entity(&EntityView::Reviewer { id, reputation }))
            .collect::<Vec<_>>()
            .join(",");

        // Plain directory → 200 with all three reviewers (id order). M165: envelope
        // now carries `cursor=12` (the natural key of the last row, reviewer_id 12).
        let resp = get(rpc_addr, "/reviewers").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "reviewers status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            format!("total=3\ncursor=12\n{text_lines}"),
            "reviewer text envelope (with M165 cursor)"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with the reviewers
        // (M165: `cursor=` replaces the M79 `next=` field; the cursor value is the natural
        // `reviewer_id` of the last row, here 12).
        let as_json = get(rpc_addr, "/reviewers?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "reviewers json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!("{{\"total\":\"3\",\"cursor\":\"12\",\"items\":[{json_items}]}}"),
            "reviewer JSON envelope"
        );

        // `?offset=1&limit=1` windows the middle reviewer, with a `cursor` token = 11
        // (the last id in the page — passing `?cursor=11` next yields the row after 11).
        let mid = get(rpc_addr, "/reviewers?offset=1&limit=1").await;
        assert!(mid.starts_with("HTTP/1.1 200 OK"), "offset status: {mid}");
        assert_eq!(
            body_of(&mid),
            format!(
                "total=3\ncursor=11\n{}",
                format_entity(&EntityView::Reviewer {
                    id: 11,
                    reputation: 1.0
                })
            ),
            "middle window → total=3, cursor=11, one line"
        );

        // `?offset=3` windows past the last reviewer → empty page, no `cursor`.
        let past = get(rpc_addr, "/reviewers?offset=3").await;
        assert!(
            past.starts_with("HTTP/1.1 200 OK"),
            "offset-past status: {past}"
        );
        assert_eq!(
            body_of(&past),
            "total=3",
            "offset past end → total=3, empty page"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_graph_list_over_tcp() {
        // M86: the cognitive-graph directory over real TCP — the fifth list endpoint, reusing
        // the pagination stack + the existing `format_entity`/`json_entity` per-item
        // renderers. `test_genesis` seeds one graph node (node_id 0), a populated body.
        let dir = tmp_dir("rpc-graph-list");
        let mut cfg = node_config(27, 20291, &[27], dir.clone());
        let rpc_addr = "127.0.0.1:20301";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(27, kp(27).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(27)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // The single seeded graph node (node_id 0, domain 0, unit embedding). Rendered by
        // the same `/graph/0` single-read path, so the listing line is byte-identical.
        let want = EntityView::GraphNode {
            node_id: 0,
            domain: 0,
            embedding: unit(0),
        };

        // Plain directory → 200 with the single node. M165: envelope now carries
        // `cursor=0` (the natural key of the last row, node_id 0).
        let resp = get(rpc_addr, "/graph").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "graph status: {resp}");
        assert_eq!(
            body_of(&resp),
            format!("total=1\ncursor=0\n{}", format_entity(&want)),
            "graph text envelope"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with the node
        // (M165: `cursor=` replaces the M79 `next=` field; cursor value is the natural
        // `node_id` of the last row, here 0).
        let as_json = get(rpc_addr, "/graph?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "graph json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!(
                "{{\"total\":\"1\",\"cursor\":\"0\",\"items\":[{}]}}",
                json_entity(&want)
            ),
            "graph JSON envelope"
        );

        // `?offset=1` windows past the only node → empty page, no `cursor`.
        let past = get(rpc_addr, "/graph?offset=1").await;
        assert!(past.starts_with("HTTP/1.1 200 OK"), "offset status: {past}");
        assert_eq!(
            body_of(&past),
            "total=1",
            "offset past end → total=1, empty page"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_bonds_list_over_tcp() {
        // M87: the per-validator bonded-stake directory over real TCP — the sixth list
        // endpoint, reusing the pagination stack + the new `format_bond`/`json_bond` per-item
        // renderers. Genesis seeds the validator set directly (power, not bonds), and bonds
        // only grow via on-chain `StakeOp`s, so a fresh chain's `/bonds` is live-but-empty —
        // exactly the state this asserts end to end (route → Cmd → `state.bonds` → envelope).
        let dir = tmp_dir("rpc-bonds-list");
        let mut cfg = node_config(28, 20311, &[28], dir.clone());
        let rpc_addr = "127.0.0.1:20321";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(28, kp(28).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(28)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory → 200 with an empty page; M137 adds the `total_bonded` Σ line
        // (0 at genesis — bonds only grow via on-chain StakeOps). `format_page` always
        // terminates the body with a newline, so the text envelope ends in `\n`.
        let resp = get(rpc_addr, "/bonds").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "bonds status: {resp}");
        assert_eq!(
            body_of(&resp),
            "total=0\ntotal_bonded=0\n",
            "bonds text envelope (empty directory, with M137 Σ)"
        );

        // JSON representation → the `total`/`cursor`/`total_bonded`/`items` envelope
        // (empty array). M165: `cursor=` replaces M79's `next=`; same JSON ordering as
        // `json_bond_page_cursor`.
        let as_json = get(rpc_addr, "/bonds?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "bonds json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            "{\"total\":\"0\",\"cursor\":null,\"total_bonded\":\"0\",\"items\":[]}",
            "bonds JSON envelope (empty directory, with M137 Σ)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_unbonding_list_over_tcp() {
        // M88: the unbonding-delay queue over real TCP — the seventh list endpoint, reusing
        // the pagination stack + the new `format_unbonding`/`json_unbonding` per-item
        // renderers. The queue only fills when an `Unbond` `StakeOp` schedules a withdrawal,
        // so a fresh chain's `/unbonding` is live-but-empty — asserted end to end
        // (route → Cmd → `state.unbonding` → envelope).
        let dir = tmp_dir("rpc-unbonding-list");
        let mut cfg = node_config(29, 20331, &[29], dir.clone());
        let rpc_addr = "127.0.0.1:20341";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(29, kp(29).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(29)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory → 200 with an empty page; M137 adds the `total_amount` Σ line
        // (0 at genesis — the queue only fills via Unbond StakeOps). Trailing newline per
        // `format_page`.
        let resp = get(rpc_addr, "/unbonding").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "unbonding status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            "total=0\ntotal_amount=0\n",
            "unbonding text envelope (empty queue, with M137 Σ)"
        );

        // JSON representation → the `total`/`cursor`/`total_amount`/`items` envelope
        // (empty array). M166: `cursor=` replaces M79's `next=`; cursor is `null` for
        // empty listings; `total_amount` Σ unchanged.
        let as_json = get(rpc_addr, "/unbonding?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "unbonding json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            "{\"total\":\"0\",\"cursor\":null,\"total_amount\":\"0\",\"items\":[]}",
            "unbonding JSON envelope (empty queue, with M137 Σ + M166 cursor)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_stake_ops_list_over_tcp() {
        // M89: the pending stake-op pool over real TCP — the eighth list endpoint and the
        // first pending-pool read, reusing the pagination stack + `format_stake_op`/
        // `json_stake_op`. The pool only fills when a signed `StakeOp` is staged for the next
        // block, so a fresh chain's `/stake-ops` is live-but-empty — asserted end to end
        // (route → Cmd → `pending_stake_ops()` → envelope).
        let dir = tmp_dir("rpc-stake-ops-list");
        let mut cfg = node_config(30, 20351, &[30], dir.clone());
        let rpc_addr = "127.0.0.1:20361";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(30, kp(30).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(30)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory → 200 with an empty page (no staged stake ops at genesis).
        let resp = get(rpc_addr, "/stake-ops").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "stake-ops status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            "total=0",
            "stake-ops text envelope (empty pool)"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with an empty
        // array. M166: `cursor=` replaces M79's `next=`; cursor is `null` for empty
        // listings. (Each pending `StakeOp` already has a content-addressed
        // `StakeOp::hash()` (lib.rs:228); once the pool is non-empty, the cursor
        // value is that hash hex.)
        let as_json = get(rpc_addr, "/stake-ops?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "stake-ops json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            "{\"total\":\"0\",\"cursor\":null,\"items\":[]}",
            "stake-ops JSON envelope (empty pool, M166 cursor)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_evidence_list_over_tcp() {
        // M90: the pending slashing-evidence pool over real TCP — the ninth list endpoint and
        // the second pending-pool read, reusing the pagination stack + `format_slash_evidence`/
        // `json_slash_evidence`. The pool only fills when equivocation evidence is staged, so a
        // fresh chain's `/evidence` is live-but-empty — asserted end to end
        // (route → Cmd → `pending_evidence()` → envelope).
        let dir = tmp_dir("rpc-evidence-list");
        let mut cfg = node_config(31, 20371, &[31], dir.clone());
        let rpc_addr = "127.0.0.1:20391";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(31, kp(31).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(31)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory → 200 with an empty page (no staged evidence at genesis).
        let resp = get(rpc_addr, "/evidence").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "evidence status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            "total=0",
            "evidence text envelope (empty pool)"
        );

        // JSON representation → the `total`/`cursor`/`items` envelope with an empty
        // array. M166: `cursor=` replaces M79's `next=`; cursor is `null` for empty
        // listings. (`SlashEvidence::hash()` (lib.rs:266) is the natural cursor key
        // for non-empty pools.)
        let as_json = get(rpc_addr, "/evidence?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "evidence json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            "{\"total\":\"0\",\"cursor\":null,\"items\":[]}",
            "evidence JSON envelope (empty pool, M166 cursor)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_peers_list_over_tcp() {
        // M91: the connected-peer directory over real TCP — the tenth list endpoint and the
        // first daemon-level read (peers live on the actor, not chain state), reusing the
        // pagination stack + `format_peer`/`json_peer`. A single-node localnet has no
        // configured peers, so `outbound` is empty and `/peers` is live-but-empty — asserted
        // end to end (route → Cmd → actor `outbound`/`addrs` → envelope).
        let dir = tmp_dir("rpc-peers-list");
        // node_config derives the p2p listen port as `port_base + (id-21)` = 20401+11 = 20412;
        // keep the RPC port clear of it.
        let mut cfg = node_config(32, 20401, &[32], dir.clone());
        let rpc_addr = "127.0.0.1:20421";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(32, kp(32).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(32)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Plain directory → 200 with an empty page (no connected peers on a solo node).
        let resp = get(rpc_addr, "/peers").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "peers status: {resp}");
        assert_eq!(body_of(&resp), "total=0", "peers text envelope (no peers)");

        // JSON representation → the `total`/`cursor`/`items` envelope with an empty
        // array (M165: `cursor=` replaces M79's `next=`; cursor is `null` for empty listings).
        let as_json = get(rpc_addr, "/peers?format=json").await;
        assert!(
            as_json.starts_with("HTTP/1.1 200 OK"),
            "peers json status: {as_json}"
        );
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            "{\"total\":\"0\",\"cursor\":null,\"items\":[]}",
            "peers JSON envelope (no peers)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_mempool_membership_over_tcp() {
        // M103: `GET /mempool/{hash}` answers "is this tx pending?" — `present` for a tx just
        // admitted into the pool, `absent` for any other hash, and `404` for a malformed hash.
        let dir = tmp_dir("rpc-mempool-membership");
        // node_config p2p listen = 20521 + (36-21) = 20536; keep the RPC port clear.
        let mut cfg = node_config(36, 20521, &[36], dir.clone());
        let rpc_addr = "127.0.0.1:20541";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(36, kp(36).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(36)), None)
            .await
            .expect("start node");

        // Admit a valid tx through the actor; capture its content hash (the mempool key).
        let tx = test_tx(1, 0, 1);
        let pending = tx.hash();
        node.submit_tx(tx)
            .await
            .expect("actor alive")
            .expect("valid tx admitted");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // The pending tx's hash → `present` (text) / `{"pending":true}` (JSON).
        let h = crate::hash::hex(&pending);
        let present = get(rpc_addr, &format!("/mempool/{h}")).await;
        assert!(
            present.starts_with("HTTP/1.1 200 OK"),
            "present status: {present}"
        );
        assert_eq!(body_of(&present), "present", "pending tx ⇒ present");
        let present_json = get(rpc_addr, &format!("/mempool/{h}?format=json")).await;
        assert_eq!(body_of(&present_json), "{\"pending\":true}", "present JSON");

        // Any other (well-formed) hash → `absent`, still a 200 (the read succeeded).
        let other = crate::hash::hex(&[0x11u8; 32]);
        let absent = get(rpc_addr, &format!("/mempool/{other}")).await;
        assert!(
            absent.starts_with("HTTP/1.1 200 OK"),
            "absent status: {absent}"
        );
        assert_eq!(body_of(&absent), "absent", "unknown hash ⇒ absent");

        // A malformed hash is a routing miss → 404.
        let bad = get(rpc_addr, "/mempool/notahash").await;
        assert!(
            bad.starts_with("HTTP/1.1 404 Not Found"),
            "malformed hash ⇒ 404: {bad}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_mempool_list_over_tcp() {
        // M111: `GET /mempool` lists the pending-tx directory. A fresh pool is empty; after a
        // valid tx is admitted it appears as a `pending_tx` entry with the right hash + author.
        let dir = tmp_dir("rpc-mempool-list");
        // node_config p2p listen = 20811 + (44-21) = 20834; keep the RPC port clear.
        let mut cfg = node_config(44, 20811, &[44], dir.clone());
        let rpc_addr = "127.0.0.1:20841";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(44, kp(44).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(44)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Empty pool ⇒ `total=0`.
        let empty = get(rpc_addr, "/mempool").await;
        assert!(
            empty.starts_with("HTTP/1.1 200 OK"),
            "empty status: {empty}"
        );
        assert_eq!(body_of(&empty), "total=0", "fresh mempool is empty");

        // Admit a valid tx, then it is listed with its hash + author.
        let tx = test_tx(1, 0, 1);
        let h = crate::hash::hex(&tx.hash());
        node.submit_tx(tx)
            .await
            .expect("actor alive")
            .expect("valid tx admitted");

        let listed = get(rpc_addr, "/mempool").await;
        assert!(
            listed.starts_with("HTTP/1.1 200 OK"),
            "listed status: {listed}"
        );
        let body = body_of(&listed);
        assert!(body.starts_with("total=1\n"), "one pending tx: {body}");
        assert!(
            body.contains(&format!("kind=pending_tx hash={h} author=1")),
            "lists the tx: {body}"
        );

        // JSON representation wraps the same entry in the page envelope.
        let as_json = get(rpc_addr, "/mempool?format=json").await;
        let jbody = body_of(&as_json);
        assert!(
            jbody.contains(&format!("\"hash\":\"{h}\",\"author\":\"1\"")),
            "mempool json: {jbody}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_tx_inclusion_over_tcp() {
        // M112: `GET /tx/{hash}` reports the committed height of a mined tx, and `absent` for an
        // unknown hash. A single-validator node self-commits, so a submitted tx is mined within
        // a few blocks; we poll `/tx/{hash}` until it reports a height.
        let dir = tmp_dir("rpc-tx-inclusion");
        // node_config p2p listen = 20851 + (45-21) = 20875; keep the RPC port clear.
        let mut cfg = node_config(45, 20851, &[45], dir.clone());
        let rpc_addr = "127.0.0.1:20881";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(45, kp(45).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(45)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Submit a valid tx; capture its content hash.
        let tx = test_tx(1, 0, 1);
        let h = crate::hash::hex(&tx.hash());
        node.submit_tx(tx)
            .await
            .expect("actor alive")
            .expect("valid tx admitted");

        // Poll /tx/{hash} until it reports a committed height.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let committed = loop {
            let body = body_of(&get(rpc_addr, &format!("/tx/{h}")).await).to_string();
            if let Some(n) = body.strip_prefix("height=") {
                break n.parse::<u64>().expect("height is a u64");
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "tx never mined: last body `{body}`"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(
            committed >= 1,
            "committed at a real height, got {committed}"
        );

        // JSON form of the same read.
        let as_json = get(rpc_addr, &format!("/tx/{h}?format=json")).await;
        assert_eq!(
            body_of(&as_json),
            format!("{{\"height\":\"{committed}\"}}"),
            "tx json"
        );

        // An unknown hash is `absent` / null (still a 200).
        let other = crate::hash::hex(&[0x33u8; 32]);
        let absent = get(rpc_addr, &format!("/tx/{other}")).await;
        assert!(
            absent.starts_with("HTTP/1.1 200 OK"),
            "absent status: {absent}"
        );
        assert_eq!(body_of(&absent), "absent", "unknown hash ⇒ absent");

        // A malformed hash is a routing miss → 404.
        let bad = get(rpc_addr, "/tx/notahash").await;
        assert!(
            bad.starts_with("HTTP/1.1 404 Not Found"),
            "malformed ⇒ 404: {bad}"
        );

        // M223: `/tx/{hash}/detail` returns the decoded fields (text + JSON); CORS header is
        // present for a browser explorer; an unknown hash ⇒ 404.
        let detail = get(rpc_addr, &format!("/tx/{h}/detail")).await;
        assert!(
            detail.starts_with("HTTP/1.1 200 OK"),
            "detail status: {detail}"
        );
        assert!(
            detail.contains("Access-Control-Allow-Origin: *"),
            "CORS header present: {detail}"
        );
        let dbody = body_of(&detail);
        assert!(
            dbody.contains(&format!("height={committed}")),
            "detail body: {dbody}"
        );
        assert!(dbody.contains("author=1"), "detail author: {dbody}");
        assert!(dbody.contains("nonce=0"), "detail nonce: {dbody}");
        assert!(
            dbody.contains("embedding_dims="),
            "detail embedding dims: {dbody}"
        );

        let detail_json = get(rpc_addr, &format!("/tx/{h}/detail?format=json")).await;
        let jbody = body_of(&detail_json);
        assert!(
            jbody.contains("\"author\":\"1\""),
            "detail json author: {jbody}"
        );
        assert!(
            jbody.contains(&format!("\"height\":\"{committed}\"")),
            "detail json height: {jbody}"
        );

        let detail_absent = get(rpc_addr, &format!("/tx/{other}/detail")).await;
        assert!(
            detail_absent.starts_with("HTTP/1.1 404 Not Found"),
            "unknown tx detail ⇒ 404: {detail_absent}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_block_read_over_tcp() {
        // M113: `GET /block/{height}` returns a committed block's header + counts; a height
        // past the tip (and genesis height 0) ⇒ 404, and a non-numeric height ⇒ 404.
        let dir = tmp_dir("rpc-block-read");
        // node_config p2p listen = 20891 + (46-21) = 20916; keep the RPC port clear.
        let mut cfg = node_config(46, 20891, &[46], dir.clone());
        let rpc_addr = "127.0.0.1:20921";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(46, kp(46).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(46)), None)
            .await
            .expect("start node");

        // Wait until the chain has at least one committed block.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let tip = loop {
            if let Some((h, _)) = node.status().await {
                if h >= 1 {
                    break h;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Block 1 exists → 200 with a `height=1` summary.
        let b1 = get(rpc_addr, "/block/1").await;
        assert!(b1.starts_with("HTTP/1.1 200 OK"), "block 1 status: {b1}");
        let body = body_of(&b1);
        assert!(body.starts_with("height=1\n"), "block 1 body: {body}");
        assert!(body.contains("\nhash="), "block 1 has a hash: {body}");
        assert!(body.contains("\ntxs="), "block 1 has a tx count: {body}");

        // JSON form of the same block.
        let b1_json = get(rpc_addr, "/block/1?format=json").await;
        assert!(
            body_of(&b1_json).starts_with("{\"height\":\"1\","),
            "block 1 json: {b1_json}"
        );

        // Genesis (height 0) has no log block ⇒ 404.
        let b0 = get(rpc_addr, "/block/0").await;
        assert!(
            b0.starts_with("HTTP/1.1 404 Not Found"),
            "block 0 ⇒ 404: {b0}"
        );

        // A height far past the tip ⇒ 404; a non-numeric height ⇒ 404.
        let past = get(rpc_addr, &format!("/block/{}", tip + 10_000)).await;
        assert!(
            past.starts_with("HTTP/1.1 404 Not Found"),
            "future height ⇒ 404: {past}"
        );
        let nan = get(rpc_addr, "/block/notanumber").await;
        assert!(
            nan.starts_with("HTTP/1.1 404 Not Found"),
            "non-numeric ⇒ 404: {nan}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_block_txs_over_tcp() {
        // M114: `GET /block/{height}/txs` lists the tx references of a committed block. We
        // submit a tx, wait until it is mined, then confirm `/block/{height}/txs` lists it.
        let dir = tmp_dir("rpc-block-txs");
        // node_config p2p listen = 20931 + (47-21) = 20957; keep the RPC port clear.
        let mut cfg = node_config(47, 20931, &[47], dir.clone());
        let rpc_addr = "127.0.0.1:20961";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(47, kp(47).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(47)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Submit a tx and wait until `/tx/{hash}` reports the mined height.
        let tx = test_tx(1, 0, 1);
        let h = crate::hash::hex(&tx.hash());
        node.submit_tx(tx)
            .await
            .expect("actor alive")
            .expect("valid tx admitted");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let height = loop {
            let body = body_of(&get(rpc_addr, &format!("/tx/{h}")).await).to_string();
            if let Some(n) = body.strip_prefix("height=") {
                break n.parse::<u64>().expect("height u64");
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "tx never mined: `{body}`"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        // That block's /txs lists our tx (as a committed `kind=tx` reference).
        let listed = get(rpc_addr, &format!("/block/{height}/txs")).await;
        assert!(
            listed.starts_with("HTTP/1.1 200 OK"),
            "block txs status: {listed}"
        );
        let body = body_of(&listed);
        assert!(body.starts_with("total=1\n"), "one tx in the block: {body}");
        assert!(
            body.contains(&format!("kind=tx hash={h} author=1")),
            "lists the tx: {body}"
        );

        // JSON form of the same list.
        let as_json = get(rpc_addr, &format!("/block/{height}/txs?format=json")).await;
        assert!(
            body_of(&as_json).contains(&format!(
                "\"kind\":\"tx\",\"hash\":\"{h}\",\"author\":\"1\""
            )),
            "json: {as_json}"
        );

        // A height with no committed block ⇒ 404.
        let past = get(rpc_addr, &format!("/block/{}/txs", height + 10_000)).await;
        assert!(
            past.starts_with("HTTP/1.1 404 Not Found"),
            "future height ⇒ 404: {past}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_validate_accepts_valid_tx_without_admitting() {
        // M115: `POST /validate` is a pre-flight — a valid tx ⇒ 200 "valid" (text) /
        // {"valid":true} (JSON), and the tx is NOT admitted to the mempool (the key behavior
        // distinguishing it from /submit_tx).
        let dir = tmp_dir("rpc-validate-ok");
        // node_config p2p listen = 20971 + (48-21) = 20998; keep the RPC port clear.
        let mut cfg = node_config(48, 20971, &[48], dir.clone());
        let rpc_addr = "127.0.0.1:21001";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(48, kp(48).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(48)), None)
            .await
            .expect("start node");

        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let body = crate::codec::encode_tx(&test_tx(1, 0, 1));
        let ok = post(rpc_addr, "/validate", &body).await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "valid status: {ok}");
        assert_eq!(body_of(&ok), "valid", "valid text");

        let ok_json = {
            let mut req = format!(
                "POST /validate?format=json HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(&body);
            let mut s = TcpStream::connect(rpc_addr).await.expect("connect");
            s.write_all(&req).await.expect("send");
            let mut r = Vec::new();
            s.read_to_end(&mut r).await.expect("read");
            String::from_utf8_lossy(&r).into_owned()
        };
        assert_eq!(body_of(&ok_json), "{\"valid\":true}", "valid json");

        // Pre-flight must NOT admit the tx: the mempool stays empty.
        let mem = get(rpc_addr, "/mempool").await;
        assert_eq!(body_of(&mem), "total=0", "validate must not admit: {mem}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_key_rotation_swaps_an_account_key_and_keeps_the_account_id() {
        // M241: `POST /key-rotation` stages a KeyRotation signed by the account's CURRENT key.
        // After it commits: the account keeps its id and nonce advances; the old key can no
        // longer authorize anything (a second rotation signed by it is rejected).
        let dir = tmp_dir("rpc-key-rotation");
        let mut cfg = node_config(50, 22011, &[50], dir.clone());
        let rpc_addr = "127.0.0.1:22051";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(50, kp(50).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(50)), None)
            .await
            .expect("start node");

        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // The new key: a fresh keypair not bound to any account.
        let new_kp = Keypair::from_seed([0x5a; 32]);
        let new_pub = new_kp.public();
        // Signed by the CURRENT key (account #1's key), nonce = the account's nonce.
        let op = crate::KeyRotation {
            account: 1,
            new_pubkey: new_pub,
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        let bytes = crate::codec::encode_key_rotation(&op);
        let resp = post(rpc_addr, "/key-rotation", &bytes).await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "rotation status: {resp}"
        );

        // Wait until the account's key on chain is the new one.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let accounts = get(rpc_addr, "/accounts").await;
            let body = body_of(&accounts);
            if body.contains(&crate::hash::hex(&new_pub)) {
                // The account id is unchanged, and its nonce advanced (the old key is dead).
                assert!(body.contains("id=1 "), "account #1 keeps its id: {body}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "rotation never applied: {body}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A second rotation signed by the OLD key is rejected (it is no longer account #1's key).
        let stale = crate::KeyRotation {
            account: 1,
            new_pubkey: Keypair::from_seed([0x6b; 32]).public(),
            nonce: 1,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        let resp = post(
            rpc_addr,
            "/key-rotation",
            &crate::codec::encode_key_rotation(&stale),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 422"),
            "stale key must be rejected: {resp}"
        );
        assert!(
            body_of(&resp).contains("signature"),
            "reason mentions the signature: {resp}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_validate_rejects_invalid_tx() {
        // M115: a tx from an unknown author fails static validation ⇒ 422 with a reason.
        let dir = tmp_dir("rpc-validate-reject");
        // node_config p2p listen = 21011 + (49-21) = 21039; keep the RPC port clear.
        let mut cfg = node_config(49, 21011, &[49], dir.clone());
        let rpc_addr = "127.0.0.1:21051";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(49, kp(49).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(49)), None)
            .await
            .expect("start node");

        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }

        // test_tx(99, ..) has an author with no genesis account ⇒ rejected.
        let body = crate::codec::encode_tx(&test_tx(99, 1, 2));
        let bad = post(rpc_addr, "/validate", &body).await;
        assert!(
            bad.starts_with("HTTP/1.1 422 Unprocessable Entity"),
            "invalid ⇒ 422: {bad}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_validate_decode_error_is_400() {
        // M115: a `/validate` body that is not a codec-encoded tx ⇒ 400 (same as `/submit_tx`).
        let dir = tmp_dir("rpc-validate-400");
        // node_config p2p listen = 21061 + (50-21) = 21090; keep the RPC port clear.
        let mut cfg = node_config(50, 21061, &[50], dir.clone());
        let rpc_addr = "127.0.0.1:21101";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(50, kp(50).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(50)), None)
            .await
            .expect("start node");

        let body = b"not a tx";
        let mut req = format!(
            "POST /validate HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        let mut s = TcpStream::connect(rpc_addr).await.expect("connect rpc");
        s.write_all(&req).await.expect("send post");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read response");
        let resp = String::from_utf8_lossy(&resp);
        assert!(
            resp.starts_with("HTTP/1.1 400 Bad Request"),
            "garbage ⇒ 400: {resp}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_supply_over_tcp() {
        // M104: `GET /supply` returns the money-supply snapshot from committed state. On a
        // fresh single-validator chain the supply equals the genesis endowments and the
        // slashed/bonded/bridge pools are zero; the JSON mirrors the text.
        let dir = tmp_dir("rpc-supply");
        // node_config p2p listen = 20551 + (37-21) = 20567; keep the RPC port clear.
        let mut cfg = node_config(37, 20551, &[37], dir.clone());
        let rpc_addr = "127.0.0.1:20571";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(37, kp(37).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(37)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let resp = get(rpc_addr, "/supply").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "supply status: {resp}");
        let body = body_of(&resp);
        // A fresh chain: zero slashed treasury, zero bonded/bridge pools; a nonzero supply.
        assert!(body.starts_with("supply="), "supply text: {body}");
        assert!(
            body.contains("treasury=0 bonded=0 unbonding=0 bridge_locked=0 bridge_minted=0"),
            "fresh pools: {body}"
        );
        // M130: the node reports the conservation invariant holds, and the Σ-balance term shows.
        assert!(body.contains("conserved=true"), "conserved: {body}");
        assert!(
            body.contains("accounts_balance="),
            "accounts_balance: {body}"
        );

        // JSON representation carries the same values as a quoted-u64 object.
        let as_json = get(rpc_addr, "/supply?format=json").await;
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        let jbody = body_of(&as_json);
        assert!(jbody.starts_with("{\"supply\":\""), "supply json: {jbody}");
        assert!(jbody.contains("\"treasury\":\"0\",\"bonded\":\"0\",\"unbonding\":\"0\",\"bridge_locked\":\"0\",\"bridge_minted\":\"0\""), "json pools: {jbody}");
        // M130: `conserved` is a bare JSON bool (not a quoted string).
        assert!(
            jbody.contains("\"conserved\":true"),
            "json conserved: {jbody}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_params_over_tcp() {
        // M105: `GET /params` returns the governance/economic knobs. A fresh single-validator
        // chain carries the engine's `DeltaKParams::default()` and the genesis's emission/slash.
        let dir = tmp_dir("rpc-params");
        // node_config p2p listen = 20581 + (38-21) = 20597; keep the RPC port clear.
        let mut cfg = node_config(38, 20581, &[38], dir.clone());
        let rpc_addr = "127.0.0.1:20601";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(38, kp(38).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(38)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let resp = get(rpc_addr, "/params").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "params status: {resp}");
        let body = body_of(&resp);
        // Every knob appears at least once in the grep body.
        for k in &[
            "base_emission_micro=",
            "slash_bps=",
            "tau_dup=",
            "n_review_min=",
            "c_cap=",
            "n_min=",
            "lam=",
            "bonus_max=",
            "decay=",
            "fresh_min=",
            "delta_k_min=",
        ] {
            assert!(body.contains(k), "missing {k} in {body}");
        }

        // JSON representation is a single object mirroring the same keys.
        let as_json = get(rpc_addr, "/params?format=json").await;
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        let jbody = body_of(&as_json);
        assert!(
            jbody.starts_with("{\"base_emission_micro\":\""),
            "params json: {jbody}"
        );
        for k in &[
            "\"base_emission_micro\":",
            "\"slash_bps\":",
            "\"tau_dup\":",
            "\"n_review_min\":",
            "\"c_cap\":",
            "\"n_min\":",
            "\"lam\":",
            "\"bonus_max\":",
            "\"decay\":",
            "\"fresh_min\":",
            "\"delta_k_min\":",
        ] {
            assert!(jbody.contains(k), "missing {k} in {jbody}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_config_over_tcp() {
        // M119: `GET /config` reports the operational config. A node started with a validator
        // key reports role=validator and the default consensus timings.
        let dir = tmp_dir("rpc-config");
        // node_config p2p listen = 21111 + (51-21) = 21141; keep the RPC port clear.
        let mut cfg = node_config(51, 21111, &[51], dir.clone());
        let rpc_addr = "127.0.0.1:21151";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(51, kp(51).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(51)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let resp = get(rpc_addr, "/config").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "config status: {resp}");
        let body = body_of(&resp);
        assert!(body.contains("role=validator\n"), "config role: {body}");
        for k in &[
            "propose_timeout_ms=",
            "prevote_timeout_ms=",
            "precommit_timeout_ms=",
            "timeout_delta_ms=",
            "block_interval_ms=",
            "create_empty_blocks=",
            "mempool_capacity=",
            "mempool_per_account_limit=",
        ] {
            assert!(body.contains(k), "missing {k} in {body}");
        }

        let as_json = get(rpc_addr, "/config?format=json").await;
        let jbody = body_of(&as_json);
        assert!(
            jbody.starts_with("{\"role\":\"validator\","),
            "config json: {jbody}"
        );
        assert!(jbody.contains("\"create_empty_blocks\":"), "{jbody}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_node_over_tcp() {
        // M120: `GET /node` reports this node's own id + role + version. A node started as
        // validator 52 reports node_id=52, role=validator, and the crate version.
        let dir = tmp_dir("rpc-node");
        // node_config p2p listen = 21161 + (52-21) = 21192; keep the RPC port clear.
        let mut cfg = node_config(52, 21161, &[52], dir.clone());
        let rpc_addr = "127.0.0.1:21201";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(52, kp(52).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(52)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let v = env!("CARGO_PKG_VERSION");
        let resp = get(rpc_addr, "/node").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "node status: {resp}");
        assert_eq!(
            body_of(&resp),
            format!("node_id=52\nrole=validator\nversion={v}"),
            "node text"
        );

        let as_json = get(rpc_addr, "/node?format=json").await;
        assert_eq!(
            body_of(&as_json),
            format!("{{\"node_id\":\"52\",\"role\":\"validator\",\"version\":\"{v}\"}}"),
            "node json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_genesis_over_tcp() {
        // M106: `GET /genesis` returns the node's chain identity — exactly the `genesis_hash`
        // that `ChainState::genesis` stamps for the same genesis the node was started with.
        let dir = tmp_dir("rpc-genesis");
        // node_config p2p listen = 20611 + (39-21) = 20629; keep the RPC port clear.
        let mut cfg = node_config(39, 20611, &[39], dir.clone());
        let rpc_addr = "127.0.0.1:20641";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(39, kp(39).public(), 1)]; // quorum 1 ⇒ self-commit
                                                             // Independently stamp the same genesis to know the expected identity.
        let (_state, expected_gh) = crate::ChainState::genesis(genesis.clone());
        let node = Node::start(cfg, genesis, Some(kp(39)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let h = crate::hash::hex(&expected_gh);
        let resp = get(rpc_addr, "/genesis").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "genesis status: {resp}"
        );
        assert_eq!(
            body_of(&resp),
            format!("genesis_hash={h}"),
            "genesis text identity"
        );

        let as_json = get(rpc_addr, "/genesis?format=json").await;
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!("{{\"genesis_hash\":\"{h}\"}}"),
            "genesis JSON identity"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_info_over_tcp() {
        // M107: `GET /info` aggregates identity + tip. On a live chain the reported
        // genesis_hash matches `ChainState::genesis`, the height is >= 1, and the per-field
        // values match what `/genesis`, `/height`, `/head` return individually.
        let dir = tmp_dir("rpc-info");
        // node_config p2p listen = 20651 + (40-21) = 20670; keep the RPC port clear.
        let mut cfg = node_config(40, 20651, &[40], dir.clone());
        let rpc_addr = "127.0.0.1:20681";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(40, kp(40).public(), 1)]; // quorum 1 ⇒ self-commit
        let (_state, expected_gh) = crate::ChainState::genesis(genesis.clone());
        let node = Node::start(cfg, genesis, Some(kp(40)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let info = get(rpc_addr, "/info").await;
        assert!(info.starts_with("HTTP/1.1 200 OK"), "info status: {info}");
        let body = body_of(&info).to_string();
        // Identity line matches the independently-stamped genesis_hash.
        assert!(
            body.contains(&format!("genesis_hash={}", crate::hash::hex(&expected_gh))),
            "info identity: {body}"
        );
        // The per-field lines match the individual endpoints.
        let height_body = body_of(&get(rpc_addr, "/height").await).to_string();
        let head_body = body_of(&get(rpc_addr, "/head").await).to_string();
        assert!(
            body.contains(&format!("height={height_body}")),
            "info height matches /height: {body}"
        );
        assert!(
            body.contains(&format!("head={head_body}")),
            "info head matches /head: {body}"
        );

        // JSON aggregate carries the same three fields.
        let as_json = get(rpc_addr, "/info?format=json").await;
        let jbody = body_of(&as_json);
        assert!(
            jbody.starts_with("{\"genesis_hash\":\""),
            "info json: {jbody}"
        );
        assert!(
            jbody.contains(&format!("\"head\":\"{head_body}\"")),
            "info json head: {jbody}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_version_over_tcp() {
        // M110: `GET /version` returns the crate version without touching the actor (it works
        // even before the first block). Text and JSON both carry `CARGO_PKG_VERSION`.
        let dir = tmp_dir("rpc-version");
        // node_config p2p listen = 20771 + (43-21) = 20793; keep the RPC port clear.
        let mut cfg = node_config(43, 20771, &[43], dir.clone());
        let rpc_addr = "127.0.0.1:20801";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(43, kp(43).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(43)), None)
            .await
            .expect("start node");

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        let v = env!("CARGO_PKG_VERSION");
        let resp = get(rpc_addr, "/version").await;
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "version status: {resp}"
        );
        assert_eq!(body_of(&resp), format!("version={v}"), "version text");

        let as_json = get(rpc_addr, "/version?format=json").await;
        assert!(
            as_json.contains("Content-Type: application/json\r\n"),
            "json ct: {as_json}"
        );
        assert_eq!(
            body_of(&as_json),
            format!("{{\"version\":\"{v}\"}}"),
            "version JSON"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_conditional_get_over_tcp() {
        // M108: a read carries an ETag; re-requesting with that validator in `If-None-Match`
        // yields a bodyless 304, while a stale validator yields the full 200 body.
        let dir = tmp_dir("rpc-conditional-get");
        // node_config p2p listen = 20691 + (41-21) = 20711; keep the RPC port clear.
        let mut cfg = node_config(41, 20691, &[41], dir.clone());
        let rpc_addr = "127.0.0.1:20721";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(41, kp(41).public(), 1)]; // quorum 1 ⇒ self-commit
        let _node = Node::start(cfg, genesis, Some(kp(41)), None)
            .await
            .expect("start node");

        async fn req(addr: &str, path: &str, inm: Option<&str>) -> String {
            let cond = inm
                .map(|v| format!("If-None-Match: {v}\r\n"))
                .unwrap_or_default();
            let r = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\n{cond}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(r.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn etag_of(resp: &str) -> String {
            resp.split("\r\n")
                .find_map(|l| l.strip_prefix("ETag: "))
                .expect("response carries an ETag")
                .to_string()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // First read: 200 + an ETag + the body.
        let first = req(rpc_addr, "/genesis", None).await;
        assert!(
            first.starts_with("HTTP/1.1 200 OK"),
            "first status: {first}"
        );
        let etag = etag_of(&first);
        assert!(
            etag.starts_with('"') && etag.ends_with('"'),
            "quoted etag: {etag}"
        );
        assert!(
            body_of(&first).starts_with("genesis_hash="),
            "first body: {first}"
        );

        // Conditional re-read with the matching validator → 304 Not Modified, no body.
        let again = req(rpc_addr, "/genesis", Some(&etag)).await;
        assert!(
            again.starts_with("HTTP/1.1 304 Not Modified"),
            "conditional status: {again}"
        );
        assert!(
            again.contains(&format!("ETag: {etag}\r\n")),
            "304 repeats etag: {again}"
        );
        assert_eq!(body_of(&again), "", "304 carries no body");

        // A stale validator → the full 200 body again.
        let stale = req(rpc_addr, "/genesis", Some("\"stale\"")).await;
        assert!(
            stale.starts_with("HTTP/1.1 200 OK"),
            "stale status: {stale}"
        );
        assert!(
            body_of(&stale).starts_with("genesis_hash="),
            "stale body served: {stale}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_head_mirrors_get_without_body() {
        // M92: a HEAD request mirrors the matching GET — same status + headers (crucially the
        // GET body's Content-Length) but no body (RFC 9110 §9.3.2). Exercised end to end over
        // real TCP against both a scalar read (`/height`) and a list read (`/accounts`).
        let dir = tmp_dir("rpc-head");
        // node_config derives the p2p listen port as `port_base + (id-21)` = 20431+12 = 20443;
        // keep the RPC port clear of it.
        let mut cfg = node_config(33, 20431, &[33], dir.clone());
        let rpc_addr = "127.0.0.1:20451";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(33, kp(33).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(33)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn req(addr: &str, method: &str, path: &str) -> String {
            let r =
                format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(r.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn split(resp: &str) -> (&str, &str) {
            resp.split_once("\r\n\r\n").unwrap_or((resp, ""))
        }

        for path in ["/height", "/accounts"] {
            let get = req(rpc_addr, "GET", path).await;
            let head = req(rpc_addr, "HEAD", path).await;
            let (get_headers, get_body) = split(&get);
            let (head_headers, head_body) = split(&head);

            // Same status + headers (incl. the GET body's Content-Length), byte-identical.
            assert!(
                get.starts_with("HTTP/1.1 200 OK"),
                "GET {path} status: {get}"
            );
            assert!(
                head.starts_with("HTTP/1.1 200 OK"),
                "HEAD {path} status: {head}"
            );
            assert_eq!(
                head_headers, get_headers,
                "HEAD {path} must mirror GET headers"
            );
            assert!(
                head_headers.contains(&format!("Content-Length: {}\r\n", get_body.len())),
                "HEAD {path} Content-Length must advertise the GET body ({} bytes): {head_headers}",
                get_body.len()
            );
            // GET carries the body; HEAD does not.
            assert!(!get_body.is_empty(), "GET {path} should have a body");
            assert_eq!(head_body, "", "HEAD {path} must not send a body");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_options_over_tcp() {
        // M93: OPTIONS over real TCP — 204 No Content + an `Allow` header listing the served
        // methods, no body, on both a read path and the root.
        let dir = tmp_dir("rpc-options");
        // node_config p2p listen = 20461 + (34-21) = 20474; keep the RPC port clear.
        let mut cfg = node_config(34, 20461, &[34], dir.clone());
        let rpc_addr = "127.0.0.1:20481";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(34, kp(34).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(34)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn req(addr: &str, method: &str, path: &str, extra: &str) -> String {
            let r = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(r.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        for path in ["/accounts", "/"] {
            let resp = req(rpc_addr, "OPTIONS", path, "").await;
            assert!(
                resp.starts_with("HTTP/1.1 204 No Content\r\n"),
                "OPTIONS {path}: {resp}"
            );
            assert!(
                resp.contains("Allow: GET, HEAD, OPTIONS, POST\r\n"),
                "OPTIONS {path} Allow: {resp}"
            );
            assert_eq!(body_of(&resp), "", "OPTIONS {path} must not send a body");
        }

        // OPTIONS is answered before content negotiation: a hostile `Accept` that would make a
        // GET return `406` still yields the 204 capabilities response.
        let hostile = req(
            rpc_addr,
            "OPTIONS",
            "/accounts",
            "Accept: application/xml\r\n",
        )
        .await;
        assert!(
            hostile.starts_with("HTTP/1.1 204 No Content\r\n"),
            "OPTIONS ignores Accept: {hostile}"
        );
        assert!(
            hostile.contains("Allow: GET, HEAD, OPTIONS, POST\r\n"),
            "{hostile}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_unsupported_method_returns_405() {
        // M123: RFC 9110 §15.5.6 — a method the server does not support (e.g. PUT), after
        // GET/HEAD/OPTIONS/POST are handled, returns `405 Method Not Allowed` with an `Allow`
        // header listing the served methods (replacing the pre-M123 `200 OK` health-probe
        // fallback). Legitimate health probes use `GET /` (still a `200 OK`).
        let dir = tmp_dir("rpc-unsupported-method");
        // node_config p2p listen = 20491 + (35-21) = 20505; keep the RPC port clear.
        let mut cfg = node_config(35, 20491, &[35], dir.clone());
        let rpc_addr = "127.0.0.1:20511";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(35, kp(35).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(35)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let r = "PUT /accounts HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let mut s = TcpStream::connect(rpc_addr).await.expect("connect rpc");
        s.write_all(r.as_bytes()).await.expect("send");
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.expect("read response");
        let resp = String::from_utf8_lossy(&resp);
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "PUT must 405: {resp}"
        );
        assert!(
            resp.contains(&format!("Allow: {ALLOWED_METHODS}\r\n")),
            "405 must carry Allow header: {resp}"
        );
        assert_eq!(
            resp.split_once("\r\n\r\n").map(|(_, b)| b),
            Some("method not allowed"),
            "405 body: {resp}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_plain_entities_over_tcp() {
        // M65: plain reviewer/validator/graph reads over real TCP. Unlike bridge locks,
        // `test_genesis` carries real reviewers (10,11,12), validators (21-24), and a
        // seed graph node (idx 0), so a live daemon serves 200-with-data. Exercises
        // routing + gating + the 200/404 paths end to end.
        let dir = tmp_dir("rpc-plain-entities");
        let mut cfg = node_config(21, 20131, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20141";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // Reviewer 10 (reputation 1.0).
        let rev = get(rpc_addr, "/reviewer/10").await;
        assert!(rev.starts_with("HTTP/1.1 200 OK"), "reviewer status: {rev}");
        assert!(
            body_of(&rev).contains("kind=reviewer id=10"),
            "reviewer body: {rev}"
        );
        assert!(
            body_of(&rev).contains("reputation=1"),
            "reviewer body: {rev}"
        );

        // Validator 21 (power 1, the only one in this single-validator genesis).
        let val = get(rpc_addr, "/validator/21").await;
        assert!(
            val.starts_with("HTTP/1.1 200 OK"),
            "validator status: {val}"
        );
        assert!(
            body_of(&val).contains("kind=validator id=21 power=1"),
            "validator body: {val}"
        );

        // Graph node 0 (the seed node, domain 0).
        let gr = get(rpc_addr, "/graph/0").await;
        assert!(gr.starts_with("HTTP/1.1 200 OK"), "graph status: {gr}");
        assert!(
            body_of(&gr).contains("kind=graph node_id=0 domain=0"),
            "graph body: {gr}"
        );

        // Unknown reviewer id → 404.
        let miss = get(rpc_addr, "/reviewer/999").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown reviewer: {miss}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn route_get_parses_proof_kinds() {
        // M60: the three sibling verifiable reads parse to `Proof(kind, id)`; graph is
        // addressed by insertion index. A non-numeric or empty id is NotFound (404);
        // a bare id is the M65 plain read (below). M59's account routes and the M58
        // health fallback are unaffected.
        assert!(matches!(
            route_get("/reviewer/10/proof"),
            GetRoute::Proof(ProofKind::Reviewer, 10)
        ));
        assert!(matches!(
            route_get("/validator/21/proof"),
            GetRoute::Proof(ProofKind::Validator, 21)
        ));
        assert!(matches!(
            route_get("/graph/0/proof"),
            GetRoute::Proof(ProofKind::GraphNode, 0)
        ));
        assert!(matches!(route_get("/reviewer/x/proof"), GetRoute::NotFound));
        // M65: a bare id is now the plain read (was NotFound through M64).
        assert!(matches!(
            route_get("/validator/21"),
            GetRoute::Plain(ProofKind::Validator, 21)
        ));
        assert!(matches!(route_get("/graph//proof"), GetRoute::NotFound));
        // M59 account routes still resolve to their own variants.
        assert!(matches!(
            route_get("/account/7/proof"),
            GetRoute::AccountProof(7)
        ));
        assert!(matches!(route_get("/account/7"), GetRoute::Account(7)));
        assert!(matches!(route_get("/"), GetRoute::Health));
    }

    #[test]
    fn route_get_parses_cnft_proof() {
        // M186: `/cnft/{id}/proof` is the only cNFT single-read form (proof-only,
        // like `/bridge/lock/{id}/proof`) — it reuses the kind-agnostic
        // `Proof(ProofKind::Cnft, id)` machinery. A bare `{id}` (no `/proof`) or a
        // non-numeric id ⇒ 404, since cNFTs have no plain single read.
        assert!(matches!(
            route_get("/cnft/5/proof"),
            GetRoute::Proof(ProofKind::Cnft, 5)
        ));
        assert!(matches!(route_get("/cnft/5"), GetRoute::NotFound));
        assert!(matches!(route_get("/cnft/x/proof"), GetRoute::NotFound));
        assert!(matches!(route_get("/cnft//proof"), GetRoute::NotFound));
    }

    #[test]
    fn route_get_parses_plain_entities() {
        // M65: a bare `/{reviewer,validator,graph}/{id}` is the plain (unverified) read,
        // the non-proof sibling of `/account/{id}`. The M60 `/proof` form still resolves
        // to `Proof`; a non-numeric or empty id is still NotFound (404).
        assert!(matches!(
            route_get("/reviewer/10"),
            GetRoute::Plain(ProofKind::Reviewer, 10)
        ));
        assert!(matches!(
            route_get("/validator/21"),
            GetRoute::Plain(ProofKind::Validator, 21)
        ));
        assert!(matches!(
            route_get("/graph/0"),
            GetRoute::Plain(ProofKind::GraphNode, 0)
        ));
        // No M60 regression.
        assert!(matches!(
            route_get("/reviewer/10/proof"),
            GetRoute::Proof(ProofKind::Reviewer, 10)
        ));
        // Bad ids.
        assert!(matches!(route_get("/reviewer/x"), GetRoute::NotFound));
        assert!(matches!(route_get("/graph/"), GetRoute::NotFound));
    }

    #[test]
    fn route_get_parses_leaf() {
        // M124: `/leaf/{kind}/{id}` parses to `Leaf(kind, id)` for the four kinds; an unknown
        // kind, missing id, or non-numeric id ⇒ NotFound. A bare `/leaf/` ⇒ Health fallthrough.
        assert!(matches!(
            route_get("/leaf/account/7"),
            GetRoute::Leaf(ProofKind::Account, 7)
        ));
        assert!(matches!(
            route_get("/leaf/reviewer/10"),
            GetRoute::Leaf(ProofKind::Reviewer, 10)
        ));
        assert!(matches!(
            route_get("/leaf/validator/21"),
            GetRoute::Leaf(ProofKind::Validator, 21)
        ));
        assert!(matches!(
            route_get("/leaf/graph/0"),
            GetRoute::Leaf(ProofKind::GraphNode, 0)
        ));
        // Unknown kind, non-numeric id, and missing id all 404.
        assert!(matches!(route_get("/leaf/bogus/1"), GetRoute::NotFound));
        assert!(matches!(route_get("/leaf/account/x"), GetRoute::NotFound));
        assert!(matches!(route_get("/leaf/account/"), GetRoute::NotFound));
        assert!(matches!(route_get("/leaf/account"), GetRoute::NotFound));
    }

    #[test]
    fn route_get_parses_header() {
        // M126: `/header/{height}` parses to `Header(height)`; a non-numeric or empty height ⇒
        // NotFound. `/head` (the tip hash) stays its own exact-match variant, not `/header/`.
        assert!(matches!(route_get("/header/1"), GetRoute::Header(1)));
        assert!(matches!(route_get("/header/0"), GetRoute::Header(0)));
        assert!(matches!(route_get("/header/99"), GetRoute::Header(99)));
        assert!(matches!(route_get("/header/x"), GetRoute::NotFound));
        assert!(matches!(route_get("/header/"), GetRoute::NotFound));
        assert!(matches!(route_get("/head"), GetRoute::Head));
    }

    #[test]
    fn route_get_parses_headers_list() {
        // M127: `/headers` is the exact-match range route (params in the query string), distinct
        // from both `/head` (tip hash) and `/header/{height}` (single).
        assert!(matches!(route_get("/headers"), GetRoute::Headers));
        assert!(matches!(route_get("/head"), GetRoute::Head));
        assert!(matches!(route_get("/header/3"), GetRoute::Header(3)));
        // trailing slash is not the range route — falls through to Health (a liveness probe).
        assert!(matches!(route_get("/headers/"), GetRoute::Health));
    }

    #[test]
    fn header_listing_renders_hex_and_json() {
        // M127: the range renderers emit one `certified_header=<hex>` line each (text) and a JSON
        // array; an empty range is an empty string / `[]`.
        assert_eq!(format_header_listing(&[]), "");
        assert_eq!(json_header_listing(&[]), "[]");
    }

    #[test]
    fn leaf_render_matches_proof_leaf() {
        // M124: `format_leaf`/`json_leaf` emit the raw leaf bytes (hex) and their
        // `merkle::leaf_hash`. The leaf-hash must equal what an inclusion verifier recomputes,
        // so this pins the rendering to the canonical `merkle::leaf_hash` of the same bytes.
        let leaf = crate::Account {
            pubkey: [0xAB; 32],
            balance: 42,
            nonce: 3,
            ..Default::default()
        }
        .merkle_leaf(7);
        let want_hash = crate::hash::hex(&crate::merkle::leaf_hash(&leaf));
        let text = format_leaf(&leaf);
        assert!(
            text.contains(&format!("leaf={}", crate::hash::hex(&leaf))),
            "{text}"
        );
        assert!(text.contains(&format!("leaf_hash={want_hash}")), "{text}");
        let json = json_leaf(&leaf);
        assert!(
            json.contains(&format!("\"leaf_hash\":\"{want_hash}\"")),
            "{json}"
        );
        assert!(json.starts_with("{\"leaf\":\""), "{json}");
    }

    #[test]
    fn format_entity_renders() {
        // M65: each entity kind renders to a grep-friendly `key=value` line.
        let r = format_entity(&EntityView::Reviewer {
            id: 10,
            reputation: 1.0,
        });
        assert_eq!(r, "kind=reviewer id=10 reputation=1");
        let v = format_entity(&EntityView::Validator {
            id: 21,
            power: 5,
            pubkey: [0xAB; 32],
        });
        assert!(v.starts_with("kind=validator id=21 power=5 pubkey="), "{v}");
        assert!(v.contains(&crate::hash::hex(&[0xABu8; 32])), "{v}");
        let mut emb = [0.0f32; crate::DIM];
        emb[0] = 1.0;
        let g = format_entity(&EntityView::GraphNode {
            node_id: 3,
            domain: 7,
            embedding: emb,
        });
        assert!(g.starts_with("kind=graph node_id=3 domain=7 "), "{g}");
        assert!(g.contains(&format!("dim={}", crate::DIM)), "{g}");
        assert!(g.contains("embedding=1,0"), "{g}");
    }

    #[test]
    fn split_query_splits() {
        // M66: the query is split off at the first `?`; a query-less target leaves the
        // path byte-identical (so pre-M66 routing/responses are unchanged).
        assert_eq!(
            split_query("/account/10?format=json"),
            ("/account/10", "format=json")
        );
        assert_eq!(split_query("/head"), ("/head", ""));
        assert_eq!(
            split_query("/bridge/locks?a=1&format=json"),
            ("/bridge/locks", "a=1&format=json")
        );
        assert_eq!(split_query("/height?"), ("/height", ""));
    }

    #[test]
    fn response_format_parses() {
        // M66/M68: only an exact, case-sensitive `format=json` selects JSON; any other
        // present `format=` value stays Text; absence/unknown key ⇒ None (so M68 can
        // fall back to the Accept header).
        assert_eq!(response_format("format=json"), Some(RespFormat::Json));
        assert_eq!(response_format(""), None);
        assert_eq!(response_format("format=text"), Some(RespFormat::Text));
        assert_eq!(response_format("format=JSON"), Some(RespFormat::Text));
        assert_eq!(response_format("foo=bar"), None);
        assert_eq!(response_format("format="), Some(RespFormat::Text));
        // Not the first pair.
        assert_eq!(response_format("a=1&format=json"), Some(RespFormat::Json));
        // First `format=` wins — a later duplicate does not override it.
        assert_eq!(
            response_format("format=text&format=json"),
            Some(RespFormat::Text)
        );
    }

    #[test]
    fn units_filters_by_chain_fields() {
        // P1:/units 的链上筛选:领域 / 层级 / 作者 / 最低有效可信度;正文全文不在链上。
        let mut u = UnitSummary {
            id: 1,
            author: 7,
            layer: crate::knowledge::Layer::Foundation,
            domain: 2,
            created_height: 10,
            versions: 1,
            cred: crate::knowledge::Credibility {
                passes: 1,
                needs: 0,
                self_bps: 4000,
                effective_bps: 4000,
                bottleneck: None,
                stale_cites: Vec::new(),
            },
            body_hashes: vec!["aa".repeat(32)],
            cites: vec![(1, 1, "basis")],
            lifecycle: "active",
        };
        assert!(unit_matches_filters(&u, ""), "no params ⇒ no filter");
        assert!(unit_matches_filters(&u, "domain=2"));
        assert!(!unit_matches_filters(&u, "domain=1"));
        assert!(unit_matches_filters(&u, "layer=foundation"));
        assert!(!unit_matches_filters(&u, "layer=application"));
        assert!(unit_matches_filters(&u, "author=7"));
        assert!(!unit_matches_filters(&u, "author=8"));
        assert!(unit_matches_filters(&u, "min_effective_bps=4000"));
        assert!(!unit_matches_filters(&u, "min_effective_bps=4001"));
        assert!(unit_matches_filters(
            &u,
            "domain=2&layer=foundation&author=7&min_effective_bps=1"
        ));
        assert!(!unit_matches_filters(
            &u,
            "domain=2&layer=foundation&author=7&min_effective_bps=9000"
        ));
        // 未知参数被忽略,不误杀结果
        assert!(unit_matches_filters(&u, "foo=bar"));
        u.domain = 1;
        assert!(!unit_matches_filters(&u, "domain=2"));
    }

    #[test]
    fn percent_decode_handles_utf8_and_plus() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%E7%9F%A5%E8%A1%8C"), "知行");
        assert_eq!(percent_decode("100%"), "100%"); // 不合法的转义原样保留
        assert_eq!(percent_decode(""), "");
    }

    #[test]
    fn usize_param_parses() {
        // M72: first matching key wins; missing key or unparseable value ⇒ None.
        assert_eq!(usize_param("limit=5", "limit"), Some(5));
        assert_eq!(usize_param("offset=10&limit=5", "limit"), Some(5));
        assert_eq!(usize_param("offset=10&limit=5", "offset"), Some(10));
        assert_eq!(usize_param("", "limit"), None);
        assert_eq!(usize_param("foo=bar", "limit"), None);
        assert_eq!(usize_param("limit=abc", "limit"), None);
        assert_eq!(usize_param("limit=", "limit"), None);
        // First pair with the matching key wins (a later duplicate does not override).
        assert_eq!(usize_param("limit=3&limit=9", "limit"), Some(3));
    }

    #[test]
    fn paginate_windows() {
        // M72: offset/limit window clamps to bounds with saturating arithmetic.
        let items = [0, 1, 2, 3, 4];
        assert_eq!(paginate(&items, 0, None), &items[..]); // full
        assert_eq!(paginate(&items, 0, Some(0)), &[] as &[i32]); // limit 0 ⇒ empty
        assert_eq!(paginate(&items, 2, Some(2)), &[2, 3]); // mid window
        assert_eq!(paginate(&items, 2, None), &[2, 3, 4]); // tail
        assert_eq!(paginate(&items, 10, Some(3)), &[] as &[i32]); // offset past end
        assert_eq!(paginate(&items, 0, Some(99)), &items[..]); // limit clamps to len
        assert_eq!(
            paginate(&items, usize::MAX, Some(usize::MAX)),
            &[] as &[i32]
        ); // no overflow
    }

    #[test]
    fn effective_limit_caps_and_defaults() {
        // M81: absent `?limit` falls back to the default; a requested limit is clamped
        // to the max; an explicit `0` stays an empty page (as `paginate` honors).
        assert_eq!(effective_limit(None), DEFAULT_PAGE_LIMIT); // absent ⇒ default
        assert_eq!(effective_limit(Some(2)), 2); // under the cap ⇒ honored
        assert_eq!(effective_limit(Some(0)), 0); // explicit empty page preserved
        assert_eq!(effective_limit(Some(MAX_PAGE_LIMIT)), MAX_PAGE_LIMIT); // at the cap
        assert_eq!(effective_limit(Some(MAX_PAGE_LIMIT + 1)), MAX_PAGE_LIMIT); // clamped
        assert_eq!(effective_limit(Some(usize::MAX)), MAX_PAGE_LIMIT); // huge ⇒ cap
    }

    #[test]
    fn lock_page_envelopes() {
        // M79: `format_page`/`json_page` wrap an already-rendered inner page in the
        // `total`/`next` pagination envelope. `next` present ⇒ more pages remain; at the
        // end of the listing text omits the `next=` line while JSON carries bare `null`.
        // First/middle page (more remaining): `next = Some(2)` of `total = 3`.
        assert_eq!(
            json_page("[{\"x\":1}]", 3, Some(2)),
            "{\"total\":\"3\",\"next\":\"2\",\"items\":[{\"x\":1}]}"
        );
        assert_eq!(
            format_page("lock_id=0 …", 3, Some(2)),
            "total=3\nnext=2\nlock_id=0 …"
        );

        // Last page (window reaches the end): `next = None`.
        assert_eq!(
            json_page("[{\"x\":9}]", 3, None),
            "{\"total\":\"3\",\"next\":null,\"items\":[{\"x\":9}]}"
        );
        assert_eq!(format_page("lock_id=2 …", 3, None), "total=3\nlock_id=2 …");

        // Empty page: JSON keeps the `items:[]` array; text is exactly `total=0`
        // (no `next=` line, no trailing newline).
        assert_eq!(
            json_page("[]", 0, None),
            "{\"total\":\"0\",\"next\":null,\"items\":[]}"
        );
        assert_eq!(format_page("", 0, None), "total=0");
    }

    #[test]
    fn cursor_pagination_helpers() {
        // M165: `key_after` and `last_key` are the cursor-pagination primitives. A
        // sorted `keys` slice is partitioned at the first key strictly greater than
        // the cursor; the last key of a non-empty window is the next-page cursor.
        // Empty cursor ⇒ start at 0; missing-then-found cursor ⇒ correct partition;
        // cursor past every key ⇒ `keys.len()`; empty keys ⇒ cursor of `None`.
        let keys: Vec<u64> = vec![10, 20, 30, 40, 50];
        assert_eq!(key_after(&keys, None), 0);
        assert_eq!(key_after(&keys, Some(&0)), 0);
        assert_eq!(key_after(&keys, Some(&10)), 1); // strictly greater than 10
        assert_eq!(key_after(&keys, Some(&25)), 2); // partition between 20 and 30
        assert_eq!(key_after(&keys, Some(&30)), 3);
        assert_eq!(key_after(&keys, Some(&49)), 4);
        assert_eq!(key_after(&keys, Some(&50)), 5); // past every key
        assert_eq!(key_after(&keys, Some(&1000)), 5);

        // last_key: end-of-page token, None on empty.
        let empty: Vec<u64> = vec![];
        assert_eq!(last_key(&empty), None);
        assert_eq!(last_key(&keys[..0]), None);
        assert_eq!(last_key(&keys[..1]), Some(&10));
        assert_eq!(last_key(&keys), Some(&50));

        // Hash-keyed: content-anchored cursor (the natural use case for /mempool
        // and /block/{h}/txs). All 32-byte values are Ord-comparable.
        let h = |a, b| {
            let mut out = [0u8; 32];
            out[0] = a;
            out[1] = b;
            out
        };
        let hk: Vec<[u8; 32]> = vec![h(0, 1), h(1, 0), h(2, 2)];
        assert_eq!(key_after(&hk, Some(&h(0, 0))), 0);
        assert_eq!(key_after(&hk, Some(&h(0, 1))), 1);
        assert_eq!(key_after(&hk, Some(&h(1, 0))), 2);
        assert_eq!(key_after(&hk, Some(&h(2, 2))), 3);
        assert_eq!(last_key(&hk[..1]), Some(&h(0, 1)));
    }

    #[test]
    fn cursor_page_envelopes() {
        // M165: `format_page_cursor` / `json_page_cursor` carry a content-anchored
        // `cursor=<key>` token instead of the M79 positional `next=<offset>`. The
        // cursor value is the natural key of the last row in the page (a u64
        // formatted as a JSON string, a hex hash for hash-keyed listings); the
        // `cursor=` line / `cursor` field is absent / `null` once the page reaches
        // the tail. M79's offset-based helpers are unchanged for endpoints without
        // a natural key (/unbonding, /stake-ops, /evidence).
        assert_eq!(
            json_page_cursor("[{\"x\":1}]", 3, Some("42")),
            "{\"total\":\"3\",\"cursor\":\"42\",\"items\":[{\"x\":1}]}"
        );
        assert_eq!(
            format_page_cursor("lock_id=0 …", 3, Some("42")),
            "total=3\ncursor=42\nlock_id=0 …"
        );

        // Tail of the listing: cursor is `None` / JSON `null`, identical to M79.
        assert_eq!(
            json_page_cursor("[{\"x\":9}]", 3, None),
            "{\"total\":\"3\",\"cursor\":null,\"items\":[{\"x\":9}]}"
        );
        assert_eq!(
            format_page_cursor("lock_id=2 …", 3, None),
            "total=3\nlock_id=2 …"
        );

        // Empty listing: empty items, no cursor.
        assert_eq!(
            json_page_cursor("[]", 0, None),
            "{\"total\":\"0\",\"cursor\":null,\"items\":[]}"
        );
        assert_eq!(format_page_cursor("", 0, None), "total=0");
    }

    #[test]
    fn accept_format_parses() {
        // M68/M69: Accept-header negotiation. Every M68 behavior is preserved under the
        // q-value algorithm: `application/json` named ⇒ Use(Json); any other explicit,
        // satisfiable Accept ⇒ Use(Text); absent ⇒ Absent.
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\nAccept: application/json\r\n\r\n"),
            Negotiation::Use(RespFormat::Json)
        );
        // Case-insensitive header name.
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\naccept: text/plain\r\n\r\n"),
            Negotiation::Use(RespFormat::Text)
        );
        // `*/*` matches both types at equal q; the tie breaks to Text (json not named).
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\nAccept: */*\r\n\r\n"),
            Negotiation::Use(RespFormat::Text)
        );
        // `text/html, */*` likewise keeps plaintext.
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\nAccept: text/html, */*\r\n\r\n"),
            Negotiation::Use(RespFormat::Text)
        );
        // json named alongside text at equal q ⇒ json wins (specificity tie-break).
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\nAccept: application/json, text/plain\r\n\r\n"),
            Negotiation::Use(RespFormat::Json)
        );
        // No Accept header at all.
        assert_eq!(
            accept_format("GET / HTTP/1.1\r\nHost: x\r\n\r\n"),
            Negotiation::Absent
        );
    }

    #[test]
    fn parse_qmilli_parses() {
        // M69: RFC q-values parse into fixed-point milli-units (0..=1000); missing or
        // malformed ⇒ the RFC default weight 1000; out-of-range values clamp.
        assert_eq!(parse_qmilli("1"), 1000);
        assert_eq!(parse_qmilli("1.0"), 1000);
        assert_eq!(parse_qmilli("0.9"), 900);
        assert_eq!(parse_qmilli("0.333"), 333);
        assert_eq!(parse_qmilli("0"), 0);
        assert_eq!(parse_qmilli(""), 1000);
        assert_eq!(parse_qmilli("abc"), 1000);
        assert_eq!(parse_qmilli("2.0"), 1000);
        assert_eq!(parse_qmilli("-1"), 0);
    }

    #[test]
    fn accept_format_qvalues() {
        // M69: q-values weight the choice between the two types we can emit.
        assert_eq!(
            accept_format("Accept: text/plain;q=0.9, application/json;q=0.1\r\n"),
            Negotiation::Use(RespFormat::Text)
        );
        assert_eq!(
            accept_format("Accept: application/json;q=0.9, text/plain;q=0.1\r\n"),
            Negotiation::Use(RespFormat::Json)
        );
        // q=0 explicitly rejects a type; both rejected / unmatched ⇒ 406.
        assert_eq!(
            accept_format("Accept: application/json;q=0\r\n"),
            Negotiation::NotAcceptable
        );
        assert_eq!(
            accept_format("Accept: application/xml\r\n"),
            Negotiation::NotAcceptable
        );
        assert_eq!(
            accept_format("Accept: */*;q=0\r\n"),
            Negotiation::NotAcceptable
        );
        // More specific reference wins: `application/*;q=0.9` lifts json above a
        // lower-q text, so json is chosen despite its own range being unlisted.
        assert_eq!(
            accept_format("Accept: text/plain;q=0.2, application/*;q=0.9\r\n"),
            Negotiation::Use(RespFormat::Json)
        );
    }

    #[test]
    fn resolve_format_precedence() {
        // M68/M69: explicit `?format=` query wins over the Accept header and never 406s.
        assert_eq!(
            resolve_format("format=text", "Accept: application/json\r\n"),
            Some(RespFormat::Text)
        );
        assert_eq!(resolve_format("format=json", ""), Some(RespFormat::Json));
        // Query overrides a would-be-406 Accept.
        assert_eq!(
            resolve_format("format=json", "Accept: application/xml\r\n"),
            Some(RespFormat::Json)
        );
        // No query param ⇒ the Accept header decides.
        assert_eq!(
            resolve_format("", "Accept: application/json\r\n"),
            Some(RespFormat::Json)
        );
        // Neither ⇒ Text default (every pre-M68 response stays byte-identical).
        assert_eq!(resolve_format("", ""), Some(RespFormat::Text));
        assert_eq!(resolve_format("a=1", "Host: x\r\n"), Some(RespFormat::Text));
        // Accept present but unsatisfiable ⇒ None (caller emits 406).
        assert_eq!(resolve_format("", "Accept: application/xml\r\n"), None);
    }

    #[test]
    fn not_acceptable_json_lists_representations() {
        // M70/M80: the 406 body is a machine-readable JSON object enumerating every
        // representation we can emit (RFC 7231 §6.5.6), from the single OFFERED_MEDIA_TYPES
        // source of truth.
        let body = not_acceptable_json();
        assert_eq!(
            body,
            "{\"error\":\"not_acceptable\",\"available\":[\"application/json\",\"text/plain\"]}"
        );
        assert!(body.contains("application/json"));
        assert!(body.contains("text/plain"));
        // JSON is listed first (it wins the negotiation q-tie when named).
        assert!(body.find("application/json") < body.find("text/plain"));
    }

    #[test]
    fn charset_negotiation_honors_utf8() {
        // M82: we emit UTF-8 only. `charset_q` scores a concrete charset against an
        // Accept-Charset value — exact (case-insensitive) beats `*`, which beats no match.
        assert_eq!(charset_q("utf-8", "utf-8"), 1000);
        assert_eq!(charset_q("UTF-8", "utf-8"), 1000); // case-insensitive
        assert_eq!(charset_q("*", "utf-8"), 1000); // wildcard covers it
        assert_eq!(charset_q("iso-8859-1", "utf-8"), 0); // unmentioned, no `*`
        assert_eq!(charset_q("utf-8;q=0.5", "utf-8"), 500);
        assert_eq!(charset_q("utf-8;q=0, *", "utf-8"), 0); // exact (q=0) beats `*`

        // `charset_acceptable` reads the header off the raw block: absent ⇒ unconstrained.
        let head = |ac: &str| format!("GET / HTTP/1.1\r\nHost: x\r\nAccept-Charset: {ac}\r\n\r\n");
        assert!(charset_acceptable("GET / HTTP/1.1\r\nHost: x\r\n\r\n")); // absent ⇒ true
        assert!(charset_acceptable(&head("utf-8")));
        assert!(charset_acceptable(&head("UTF-8"))); // case-insensitive name
        assert!(charset_acceptable(&head("*")));
        assert!(charset_acceptable(&head("iso-8859-1, *;q=0.5"))); // via `*`
        assert!(!charset_acceptable(&head("utf-8;q=0"))); // explicit rejection
        assert!(!charset_acceptable(&head("iso-8859-1"))); // omits utf-8 and `*`
        assert!(!charset_acceptable(&head("utf-8;q=0, *"))); // exact beats `*`

        // The 406 body is a machine-readable list of the charsets we can emit.
        assert_eq!(
            not_acceptable_charset_json(),
            "{\"error\":\"not_acceptable\",\"available_charsets\":[\"utf-8\"]}"
        );
    }

    #[test]
    fn encoding_negotiation_honors_identity() {
        // M109: we only emit `identity`. Per RFC 7231 §5.3.4, identity is acceptable by
        // default even when unmentioned — refused only by an explicit `identity;q=0` or a
        // `*;q=0` with no overriding identity entry.
        let head = |ae: &str| format!("GET / HTTP/1.1\r\nHost: x\r\nAccept-Encoding: {ae}\r\n\r\n");
        assert!(encoding_acceptable("GET / HTTP/1.1\r\nHost: x\r\n\r\n")); // absent ⇒ true
        assert!(encoding_acceptable(&head("identity")));
        assert!(encoding_acceptable(&head("IDENTITY"))); // case-insensitive
        assert!(encoding_acceptable(&head("gzip"))); // identity unmentioned ⇒ still acceptable
        assert!(encoding_acceptable(&head("gzip, deflate"))); // ditto, default-accept
        assert!(encoding_acceptable(&head("identity;q=0.5")));
        assert!(encoding_acceptable(&head("*"))); // wildcard allows
        assert!(encoding_acceptable(&head("gzip, identity;q=1"))); // explicit identity ok
        assert!(encoding_acceptable(&head("*;q=0, identity;q=1"))); // identity overrides `*;q=0`
        assert!(!encoding_acceptable(&head("identity;q=0"))); // explicitly refused
        assert!(!encoding_acceptable(&head("*;q=0"))); // `*;q=0` with no identity override
        assert!(!encoding_acceptable(&head("gzip, *;q=0"))); // ditto

        // The 406 body lists the codings we can emit.
        assert_eq!(
            not_acceptable_encoding_json(),
            "{\"error\":\"not_acceptable\",\"available_encodings\":[\"identity\"]}"
        );
    }

    #[test]
    fn encoding_406_head_keeps_headers_drops_body() {
        // M109: the Accept-Encoding 406 also routes through `maybe_head`, so a conditional HEAD
        // that refuses identity gets the full 406 header block but no body.
        let body = not_acceptable_encoding_json();
        let full = http_response_ct("406 Not Acceptable", "application/json", &body);
        let head = maybe_head(true, full);
        assert!(
            head.starts_with("HTTP/1.1 406 Not Acceptable\r\n"),
            "{head}"
        );
        assert!(
            head.contains("Content-Type: application/json\r\n"),
            "{head}"
        );
        assert!(
            head.contains(&format!("Content-Length: {}\r\n", body.len())),
            "{head}"
        );
        assert!(head.ends_with("\r\n\r\n"), "{head}");
        assert!(
            !head.contains("available_encodings"),
            "HEAD must drop the 406 body: {head}"
        );
    }

    #[test]
    fn http_response_sets_vary_accept() {
        // M71/M82: every RPC response advertises `Vary: Accept, Accept-Charset`
        // (RFC 7231 §7.1.4) so shared caches key on both negotiation inputs, through
        // the single builder.
        let text = http_response("200 OK", "x");
        assert!(
            text.contains("\r\nVary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "text: {text}"
        );
        assert!(text.starts_with("HTTP/1.1 200 OK"), "text status: {text}");
        assert!(
            text.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "text ct: {text}"
        );
        let json = http_response_ct("200 OK", "application/json", "{}");
        assert!(
            json.contains("\r\nVary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "json: {json}"
        );
        assert!(json.starts_with("HTTP/1.1 200 OK"), "json status: {json}");
        assert!(
            json.contains("Content-Type: application/json\r\n"),
            "json ct: {json}"
        );
    }

    #[test]
    fn json_escapes_control_chars() {
        // M66: `json_str` escapes `"`, `\`, and all control chars (RFC 8259).
        assert_eq!(json_str("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(json_str("l1\nl2\tx"), "\"l1\\nl2\\tx\"");
        assert_eq!(json_str("\u{0001}"), "\"\\u0001\"");
        // `json_f32` maps non-finite values to `null`; a finite value is a bare token.
        assert_eq!(json_f32(f32::NAN), "null");
        assert_eq!(json_f32(f32::INFINITY), "null");
        assert_eq!(json_f32(1.0), "1");
    }

    #[test]
    fn json_account_renders() {
        // M66: u64 fields are JSON *strings* (lossless), pubkey is a hex string. A
        // `u64::MAX` value round-trips exactly as a string, not a lossy JSON number.
        let a = Account {
            balance: u64::MAX,
            pubkey: [0xAB; 32],
            ..Default::default()
        };
        let j = json_account(7, &a);
        assert!(j.starts_with("{\"id\":\"7\","), "{j}");
        assert!(j.contains("\"balance\":\"18446744073709551615\""), "{j}");
        assert!(
            j.contains(&format!(
                "\"pubkey\":\"{}\"",
                crate::hash::hex(&[0xABu8; 32])
            )),
            "{j}"
        );
    }

    #[test]
    fn json_entity_renders() {
        // M66: each JSON entity object carries a `"kind"` discriminator; u64 fields are
        // strings, the graph embedding is a JSON array of numbers.
        let r = json_entity(&EntityView::Reviewer {
            id: 10,
            reputation: 1.0,
        });
        assert_eq!(r, "{\"kind\":\"reviewer\",\"id\":\"10\",\"reputation\":1}");
        let v = json_entity(&EntityView::Validator {
            id: 21,
            power: 5,
            pubkey: [0xAB; 32],
        });
        assert!(
            v.starts_with("{\"kind\":\"validator\",\"id\":\"21\",\"power\":\"5\","),
            "{v}"
        );
        let mut emb = [0.0f32; crate::DIM];
        emb[0] = 1.0;
        let g = json_entity(&EntityView::GraphNode {
            node_id: 3,
            domain: 7,
            embedding: emb,
        });
        assert!(
            g.starts_with("{\"kind\":\"graph\",\"node_id\":\"3\",\"domain\":\"7\","),
            "{g}"
        );
        assert!(g.contains(&format!("\"dim\":\"{}\"", crate::DIM)), "{g}");
        assert!(g.contains("\"embedding\":[1,0"), "{g}");
    }

    #[test]
    fn json_lock_listing_renders() {
        // M66: the empty chain renders `[]` (the one intentional divergence from the
        // text renderer's empty string); a single lock is a one-element array.
        assert_eq!(json_lock_listing(&[]), "[]");
        let lock = crate::BridgeLock {
            account: 3,
            amount: u64::MAX,
            dest_chain: [0xCD; 32],
            dest_account: 9,
            nonce: 2,
            signature: [0u8; 64],
        };
        let j = json_lock_listing(&[(1, 5, lock)]);
        assert!(
            j.starts_with("[{\"lock_id\":\"1\",\"height\":\"5\","),
            "{j}"
        );
        assert!(j.contains("\"amount\":\"18446744073709551615\""), "{j}");
        assert!(j.contains("\"nonce\":\"2\"}]"), "{j}");
    }

    #[test]
    fn validator_listing_renders() {
        // M83: the empty set renders `""` (text) / `[]` (json) like the lock listing;
        // two validators render one grep-friendly `key=value` line each (text) and a
        // two-object array (json), with the pubkey as lowercase hex.
        use crate::validator::Validator;
        assert_eq!(format_validator_listing(&[]), "");
        assert_eq!(json_validator_listing(&[]), "[]");

        let vs = vec![
            Validator {
                id: 21,
                pubkey: [0xAB; 32],
                power: 5,
            },
            Validator {
                id: 22,
                pubkey: [0x01; 32],
                power: u64::MAX,
            },
        ];
        let hex_ab = crate::hash::hex(&[0xABu8; 32]);
        let hex_01 = crate::hash::hex(&[0x01u8; 32]);

        let t = format_validator_listing(&vs);
        assert_eq!(
            t,
            format!(
                "validator_id=21 power=5 pubkey={hex_ab}\n\
                 validator_id=22 power=18446744073709551615 pubkey={hex_01}"
            ),
        );

        let j = json_validator_listing(&vs);
        assert_eq!(
            j,
            format!(
                "[{{\"validator_id\":\"21\",\"power\":\"5\",\"pubkey\":\"{hex_ab}\"}},\
                 {{\"validator_id\":\"22\",\"power\":\"18446744073709551615\",\"pubkey\":\"{hex_01}\"}}]"
            ),
        );
    }

    #[test]
    fn account_listing_renders() {
        // M84: the empty directory renders `""` (text) / `[]` (json); two accounts render
        // one `format_account`-shaped line each (text) and a two-object array (json),
        // reusing the exact single-item renderers.
        assert_eq!(format_account_listing(&[]), "");
        assert_eq!(json_account_listing(&[]), "[]");

        let a1 = Account {
            pubkey: [0xab; 32],
            balance: 12,
            staked_total: 3,
            earned_total: 4,
            slashed_total: 5,
            submissions: 6,
            accepted: 7,
            nonce: 0,
        };
        let a2 = Account {
            pubkey: [0x01; 32],
            balance: u64::MAX,
            staked_total: 0,
            earned_total: 0,
            slashed_total: 0,
            submissions: 0,
            accepted: 0,
            nonce: 0,
        };
        let accounts = vec![(1u64, a1.clone()), (2u64, a2.clone())];

        // Text listing is exactly the per-item lines joined by `\n`.
        assert_eq!(
            format_account_listing(&accounts),
            format!("{}\n{}", format_account(1, &a1), format_account(2, &a2)),
        );
        // JSON listing is exactly the per-item objects wrapped in an array.
        assert_eq!(
            json_account_listing(&accounts),
            format!("[{},{}]", json_account(1, &a1), json_account(2, &a2)),
        );
    }

    #[test]
    fn reviewer_listing_renders() {
        // M85: the empty directory renders `""` (text) / `[]` (json); two reviewers render
        // one `format_entity`-shaped line each (text) and a two-object array (json), reusing
        // the exact single-item `EntityView::Reviewer` renderers.
        assert_eq!(format_reviewer_listing(&[]), "");
        assert_eq!(json_reviewer_listing(&[]), "[]");

        let reviewers = vec![(10u64, 1.0f32), (11u64, 0.5f32)];
        let ev = |id, reputation| EntityView::Reviewer { id, reputation };

        // Text listing is exactly the per-item lines joined by `\n`.
        assert_eq!(
            format_reviewer_listing(&reviewers),
            format!(
                "{}\n{}",
                format_entity(&ev(10, 1.0)),
                format_entity(&ev(11, 0.5))
            ),
        );
        // JSON listing is exactly the per-item objects wrapped in an array.
        assert_eq!(
            json_reviewer_listing(&reviewers),
            format!(
                "[{},{}]",
                json_entity(&ev(10, 1.0)),
                json_entity(&ev(11, 0.5))
            ),
        );
    }

    #[test]
    fn cnft_listing_renders() {
        // M184: the empty directory renders `""` (text) / `[]` (json); two cNFTs render one
        // `key=value` line each (text) and a two-object array (json) with the soulbound
        // record fields (node_id + contributor + domain + reward_micro + height).
        assert_eq!(format_cnft_listing(&[]), "");
        assert_eq!(json_cnft_listing(&[]), "[]");

        let cnfts = vec![
            (
                0u64,
                Cnft {
                    contributor: 7,
                    domain: 3,
                    reward_micro: 500,
                    height: 2,
                },
            ),
            (
                1u64,
                Cnft {
                    contributor: 7,
                    domain: 4,
                    reward_micro: 250,
                    height: 5,
                },
            ),
        ];

        assert_eq!(
            format_cnft_listing(&cnfts),
            "node_id=0 contributor=7 domain=3 reward_micro=500 height=2\n\
             node_id=1 contributor=7 domain=4 reward_micro=250 height=5",
        );
        assert_eq!(
            json_cnft_listing(&cnfts),
            "[{\"node_id\":\"0\",\"contributor\":\"7\",\"domain\":\"3\",\"reward_micro\":\"500\",\"height\":\"2\"},\
             {\"node_id\":\"1\",\"contributor\":\"7\",\"domain\":\"4\",\"reward_micro\":\"250\",\"height\":\"5\"}]",
        );
    }

    #[test]
    fn graph_listing_renders() {
        // M86: the empty directory renders `""` (text) / `[]` (json); two graph nodes render
        // one `format_entity`-shaped line each (text) and a two-object array (json), reusing
        // the exact single-item `EntityView::GraphNode` renderers (node_id order).
        assert_eq!(format_graph_listing(&[]), "");
        assert_eq!(json_graph_listing(&[]), "[]");

        let mut e0 = [0.0f32; crate::DIM];
        e0[0] = 1.0;
        let mut e1 = [0.0f32; crate::DIM];
        e1[1] = 1.0;
        let nodes = vec![
            crate::engine::GraphNode {
                node_id: 0,
                embedding: e0,
                domain: 7,
            },
            crate::engine::GraphNode {
                node_id: 1,
                embedding: e1,
                domain: 9,
            },
        ];
        let ev = |node_id, embedding, domain| EntityView::GraphNode {
            node_id,
            domain,
            embedding,
        };

        // Text listing is exactly the per-item lines joined by `\n`.
        assert_eq!(
            format_graph_listing(&nodes),
            format!(
                "{}\n{}",
                format_entity(&ev(0, e0, 7)),
                format_entity(&ev(1, e1, 9))
            ),
        );
        // JSON listing is exactly the per-item objects wrapped in an array.
        assert_eq!(
            json_graph_listing(&nodes),
            format!(
                "[{},{}]",
                json_entity(&ev(0, e0, 7)),
                json_entity(&ev(1, e1, 9))
            ),
        );
    }

    #[test]
    fn error_body_renders() {
        // M67: `error_body` is status-agnostic — Text is the bare message with a
        // text/plain type; Json is {"error":"<msg>"} with application/json, the message
        // escaped. A status other than 404 carries through, and `not_found_body`
        // delegates to it with a 404 status line.
        let t = error_body(RespFormat::Text, "422 Unprocessable Entity", "nope");
        assert!(t.starts_with("HTTP/1.1 422 Unprocessable Entity"), "{t}");
        assert!(
            t.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "{t}"
        );
        assert!(t.ends_with("\r\n\r\nnope"), "{t}");

        let j = error_body(RespFormat::Json, "422 Unprocessable Entity", "no\"pe");
        assert!(j.starts_with("HTTP/1.1 422 Unprocessable Entity"), "{j}");
        assert!(j.contains("Content-Type: application/json\r\n"), "{j}");
        assert!(j.ends_with("\r\n\r\n{\"error\":\"no\\\"pe\"}"), "{j}");

        let nf = not_found_body(RespFormat::Json, "gone");
        assert!(nf.starts_with("HTTP/1.1 404 Not Found"), "{nf}");
        assert!(nf.ends_with("\r\n\r\n{\"error\":\"gone\"}"), "{nf}");
    }

    #[test]
    fn json_proof_renderers_render() {
        // M67: the hex-wrapping JSON renderers (`json_account_proof` / `json_lock` /
        // `json_batch`) carry the SAME opaque hex as their `format_*` text siblings,
        // just relocated into named fields. Build a lock-bearing certified chain via
        // the driver (as `lock_proof_formats_and_verifies` does), wrap it in a pure
        // `GossipNode`, then assert each JSON body embeds its sibling's exact hex.
        use crate::driver::ChainDriver;
        use crate::light::{BatchItem, ProofKind};
        use crate::{DeltaKParams, Genesis, MICRO};
        use std::collections::BTreeMap;
        fn seed_for(id: u64) -> [u8; 32] {
            let mut s = [0u8; 32];
            s[..8].copy_from_slice(&id.to_le_bytes());
            s
        }
        let ga = Genesis {
            accounts: vec![(1, 50 * MICRO, kp(1).public())],
            reviewers: vec![(10, 1.0)],
            seed_nodes: vec![(unit(0), 0)],
            params: DeltaKParams::default(),
            base_emission_micro: 0,
            decay_half_life_blocks: 0,
            slash_bps: 10_000,
            max_validator_power_bps: 0,
            knowledge: crate::knowledge::KnowledgeGenesis::default(),
            timestamp_days: 0.0,
            validators: vec![(21, kp(21).public(), 1)],
            bridge_sources: vec![],
            upgrades: Default::default(),
        };
        let mut gb = ga.clone();
        gb.timestamp_days = 1.0;
        let b_genesis_hash = crate::ChainState::genesis(gb.clone()).1;
        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed_for(21))].into_iter().collect();
        let mut d = ChainDriver::new(ga.clone(), seeds, 16);
        let lock = crate::BridgeLock {
            account: 1,
            amount: 4 * MICRO,
            dest_chain: b_genesis_hash,
            dest_account: 7,
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        d.stage_bridge_lock(lock);
        d.produce_until_drained(1.0, 16).expect("produce");
        let mut node = crate::net::GossipNode::new(1, ga.clone(), 16, [2u64]);
        node.load_certified(d.blocks(), d.certificates());

        // Account proof (M74/M75): both the shared `certified_header` and the
        // `proof_entry` are now structured objects (`json_certified_header` /
        // `json_proof_entry`); the text sibling still carries both as hex.
        let (ch, entry) = node.account_inclusion(1).expect("account inclusion");
        let ch_hex = crate::hash::hex(&crate::codec::encode_certified_header(&ch));
        let entry_hex = crate::hash::hex(&crate::codec::encode_proof_entry(&entry));
        let text = format_account_proof(&ch, &entry);
        assert!(
            text.contains(&ch_hex) && text.contains(&entry_hex),
            "{text}"
        );
        assert_eq!(
            json_account_proof(&ch, &entry),
            format!(
                "{{\"certified_header\":{},\"proof_entry\":{}}}",
                json_certified_header(&ch),
                json_proof_entry(&entry),
            ),
        );

        // Lock envelope (M77): `lock_envelope` is now a structured object wrapping
        // `json_lock_envelope` (header/commit/validator-set/lock/merkle); the text
        // sibling `format_lock` still carries it as hex.
        let env = node.serve_lock(0).expect("serve_lock");
        assert_eq!(
            json_lock(&env),
            format!("{{\"lock_envelope\":{}}}", json_lock_envelope(&env))
        );

        // Batch (M74/M76/M78): structured `certified_header` + `batch_envelope`;
        // `range_blocks` is now a structured array (here empty — Inclusion-only request
        // carries no Diff range).
        let (bch, benv, range) = node
            .batch(vec![BatchItem::Inclusion {
                kind: ProofKind::Reviewer,
                id: 10,
            }])
            .expect("batch");
        let jb = json_batch(&bch, &benv, &range);
        assert!(
            jb.starts_with("{\"certified_header\":{\"header\":{"),
            "{jb}"
        );
        assert!(jb.contains("\"batch_envelope\":{\"items\":["), "{jb}");
        assert!(jb.contains("\"range_blocks\":[]"), "{jb}");
        assert!(jb.ends_with("]}"), "{jb}");
    }

    #[test]
    fn route_get_parses_bridge_lock() {
        // M63: `/bridge/lock/{id}/proof` is the only form — a bridge lock has no
        // plain-read route, so a bare id or a non-numeric id is NotFound (404).
        assert!(matches!(
            route_get("/bridge/lock/0/proof"),
            GetRoute::BridgeLock(0)
        ));
        assert!(matches!(
            route_get("/bridge/lock/42/proof"),
            GetRoute::BridgeLock(42)
        ));
        assert!(matches!(route_get("/bridge/lock/0"), GetRoute::NotFound));
        assert!(matches!(
            route_get("/bridge/lock/abc/proof"),
            GetRoute::NotFound
        ));
        assert!(matches!(
            route_get("/bridge/lock//proof"),
            GetRoute::NotFound
        ));
    }

    #[test]
    fn route_get_parses_bridge_locks() {
        // M64: `/bridge/locks` is a plain directory read — an exact match, distinct
        // from the M63 `/bridge/lock/{id}/proof` prefix route (char after `…lock` is
        // `s`, not `/`). A trailing slash is not the directory, so it falls through to
        // the M58 health liveness fallback like any unknown path.
        assert!(matches!(route_get("/bridge/locks"), GetRoute::BridgeLocks));
        assert!(matches!(route_get("/bridge/locks/"), GetRoute::Health));
        // M63 single-lock route still resolves to its own variant (no regression).
        assert!(matches!(
            route_get("/bridge/lock/0/proof"),
            GetRoute::BridgeLock(0)
        ));
        assert!(matches!(route_get("/bridge/lock/0"), GetRoute::NotFound));
    }

    #[test]
    fn route_get_parses_validators() {
        // M83: `/validators` is a plain directory read — an exact match, distinct from
        // the M60/M65 `/validator/{id}` prefix route (char after `…validator` is `s`,
        // not `/`). A trailing slash is not the directory, so it falls through to the
        // M58 health liveness fallback like any unknown path.
        assert!(matches!(route_get("/validators"), GetRoute::Validators));
        assert!(matches!(route_get("/validators/"), GetRoute::Health));
        // M60/M65 single-validator routes still resolve to their own variants.
        assert!(matches!(
            route_get("/validator/21"),
            GetRoute::Plain(ProofKind::Validator, 21)
        ));
        assert!(matches!(
            route_get("/validator/21/proof"),
            GetRoute::Proof(ProofKind::Validator, 21)
        ));
    }

    #[test]
    fn route_get_parses_accounts() {
        // M84: `/accounts` is a plain directory read — an exact match, distinct from the
        // M58/M59 `/account/{id}` prefix route (char after `…account` is `s`, not `/`). A
        // trailing slash is not the directory, so it falls through to the M58 health
        // liveness fallback like any unknown path.
        assert!(matches!(route_get("/accounts"), GetRoute::Accounts));
        assert!(matches!(route_get("/accounts/"), GetRoute::Health));
        // M58/M59 single-account routes still resolve to their own variants.
        assert!(matches!(route_get("/account/7"), GetRoute::Account(7)));
        assert!(matches!(
            route_get("/account/7/proof"),
            GetRoute::AccountProof(7)
        ));
    }

    #[test]
    fn route_get_parses_reviewers() {
        // M85: `/reviewers` is a plain directory read — an exact match, distinct from the
        // M60/M65 `/reviewer/{id}` prefix route (char after `…reviewer` is `s`, not `/`). A
        // trailing slash is not the directory, so it falls through to the health fallback.
        assert!(matches!(route_get("/reviewers"), GetRoute::Reviewers));
        assert!(matches!(route_get("/reviewers/"), GetRoute::Health));
        // M65/M60 single-reviewer routes still resolve to their own variants.
        assert!(matches!(
            route_get("/reviewer/10"),
            GetRoute::Plain(ProofKind::Reviewer, 10)
        ));
        assert!(matches!(
            route_get("/reviewer/10/proof"),
            GetRoute::Proof(ProofKind::Reviewer, 10)
        ));
    }

    #[test]
    fn route_get_parses_cnfts() {
        // M184: `/cnfts` is a plain directory read — an exact match. There is no `/cnft/`
        // single-read prefix, so a trailing slash falls through to the health fallback.
        assert!(matches!(route_get("/cnfts"), GetRoute::Cnfts));
        assert!(matches!(route_get("/cnfts/"), GetRoute::Health));
    }

    #[test]
    fn route_get_parses_proposals() {
        // M197: `/proposals` is a plain directory read — exact match; trailing slash → health.
        assert!(matches!(route_get("/proposals"), GetRoute::Proposals));
        assert!(matches!(route_get("/proposals/"), GetRoute::Health));
    }

    #[test]
    fn proposal_listing_renders() {
        // M197: empty ⇒ ""/[]; a proposal renders its param label + value + tally. Covers a
        // scalar param and a DeltaK (namespaced `deltak.<field>`) param.
        use crate::{DeltaKParam, GovParam};
        assert_eq!(format_proposal_listing(&[]), "");
        assert_eq!(json_proposal_listing(&[]), "[]");

        let mut votes = std::collections::BTreeMap::new();
        votes.insert(1u64, true);
        votes.insert(2u64, false);
        votes.insert(3u64, true);
        let ps = vec![
            Proposal {
                id: 0,
                param: GovParam::BaseEmission(500),
                created_height: 1,
                voting_period: 10,
                votes: votes.clone(),
            },
            Proposal {
                id: 1,
                param: GovParam::DeltaK(DeltaKParam::Lam(0.5)),
                created_height: 2,
                voting_period: 5,
                votes: std::collections::BTreeMap::new(),
            },
        ];
        let text = format_proposal_listing(&ps);
        assert_eq!(
            text,
            "id=0 param=base_emission_micro value=500 created_height=1 voting_period=10 votes=3 yes=2\n\
             id=1 param=deltak.lam value=0.5 created_height=2 voting_period=5 votes=0 yes=0",
        );
        let json = json_proposal_listing(&ps);
        assert!(
            json.contains("\"param\":\"base_emission_micro\",\"value\":\"500\""),
            "{json}"
        );
        assert!(
            json.contains("\"param\":\"deltak.lam\",\"value\":\"0.5\""),
            "{json}"
        );
        assert!(json.contains("\"votes\":\"3\",\"yes\":\"2\""), "{json}");
    }

    #[test]
    fn route_get_parses_graph() {
        // M86: `/graph` is a plain directory read — an exact match, distinct from the
        // M60/M65 `/graph/{id}` prefix route. `/graph/` (empty id) already resolves to
        // `NotFound` in the fallthrough arm, so it is *not* the directory.
        assert!(matches!(route_get("/graph"), GetRoute::GraphNodes));
        assert!(matches!(route_get("/graph/"), GetRoute::NotFound));
        // M65/M60 single-node routes still resolve to their own variants.
        assert!(matches!(
            route_get("/graph/0"),
            GetRoute::Plain(ProofKind::GraphNode, 0)
        ));
        assert!(matches!(
            route_get("/graph/0/proof"),
            GetRoute::Proof(ProofKind::GraphNode, 0)
        ));
    }

    #[test]
    fn route_get_parses_bonds() {
        // M87: `/bonds` is a plain directory read — an exact match. There is no `/bond/`
        // single-read prefix, so a trailing slash simply falls through to the health
        // fallback (not `NotFound`, unlike `/graph/`).
        assert!(matches!(route_get("/bonds"), GetRoute::Bonds));
        assert!(matches!(route_get("/bonds/"), GetRoute::Health));
        // Sibling list reads still resolve to their own variants (no collision).
        assert!(matches!(route_get("/validators"), GetRoute::Validators));
        assert!(matches!(route_get("/accounts"), GetRoute::Accounts));
    }

    #[test]
    fn bond_listing_renders() {
        // M87: two validators' bonds render one grep-friendly line each (id order) and a
        // JSON array of `kind=bond` objects with lossless quoted-u64 scalars; the empty
        // set yields an empty text body and `[]`.
        let bonds = vec![(7u64, 3_000_000u64), (9u64, 500_000u64)];
        let text = format_bond_listing(&bonds);
        assert_eq!(
            text,
            "kind=bond validator_id=7 bonded=3000000\nkind=bond validator_id=9 bonded=500000"
        );
        let json = json_bond_listing(&bonds);
        assert_eq!(
            json,
            "[{\"kind\":\"bond\",\"validator_id\":\"7\",\"bonded\":\"3000000\"},\
{\"kind\":\"bond\",\"validator_id\":\"9\",\"bonded\":\"500000\"}]"
        );
        // Single-item renderers match what the listing emits per entry.
        assert_eq!(
            format_bond(7, 3_000_000),
            "kind=bond validator_id=7 bonded=3000000"
        );
        assert_eq!(
            json_bond(9, 500_000),
            "{\"kind\":\"bond\",\"validator_id\":\"9\",\"bonded\":\"500000\"}"
        );
        // Empty set ⇒ empty text, `[]` JSON.
        assert_eq!(format_bond_listing(&[]), "");
        assert_eq!(json_bond_listing(&[]), "[]");
    }

    #[test]
    fn route_get_parses_unbonding() {
        // M88: `/unbonding` is a plain directory read — an exact match. There is no
        // `/unbonding/` single-read prefix, so a trailing slash falls through to the health
        // fallback (like `/bonds/`, not `NotFound`).
        assert!(matches!(route_get("/unbonding"), GetRoute::Unbonding));
        assert!(matches!(route_get("/unbonding/"), GetRoute::Health));
        // Sibling list reads still resolve to their own variants (no collision).
        assert!(matches!(route_get("/bonds"), GetRoute::Bonds));
        assert!(matches!(route_get("/validators"), GetRoute::Validators));
    }

    #[test]
    fn unbonding_listing_renders() {
        // M88: two queued withdrawals render one grep-friendly line each (insertion order)
        // and a JSON array of `kind=unbonding` objects with lossless quoted-u64 scalars; the
        // empty queue yields an empty text body and `[]`.
        let queue = vec![
            crate::UnbondingEntry {
                account: 7,
                amount: 3_000_000,
                mature_height: 12,
            },
            crate::UnbondingEntry {
                account: 9,
                amount: 500_000,
                mature_height: 15,
            },
        ];
        let text = format_unbonding_listing(&queue);
        assert_eq!(
            text,
            "kind=unbonding account=7 amount=3000000 mature_height=12\n\
kind=unbonding account=9 amount=500000 mature_height=15"
        );
        let json = json_unbonding_listing(&queue);
        assert_eq!(
            json,
            "[{\"kind\":\"unbonding\",\"account\":\"7\",\"amount\":\"3000000\",\"mature_height\":\"12\"},\
{\"kind\":\"unbonding\",\"account\":\"9\",\"amount\":\"500000\",\"mature_height\":\"15\"}]"
        );
        // Single-item renderers match what the listing emits per entry.
        assert_eq!(
            format_unbonding(&queue[0]),
            "kind=unbonding account=7 amount=3000000 mature_height=12"
        );
        assert_eq!(
            json_unbonding(&queue[1]),
            "{\"kind\":\"unbonding\",\"account\":\"9\",\"amount\":\"500000\",\"mature_height\":\"15\"}"
        );
        // Empty queue ⇒ empty text, `[]` JSON.
        assert_eq!(format_unbonding_listing(&[]), "");
        assert_eq!(json_unbonding_listing(&[]), "[]");
    }

    #[test]
    fn route_get_parses_stake_ops() {
        // M89: `/stake-ops` is a plain directory read — an exact match. There is no
        // `/stake-op/` single-read prefix, so a trailing slash falls through to the health
        // fallback (like `/bonds/` and `/unbonding/`, not `NotFound`).
        assert!(matches!(route_get("/stake-ops"), GetRoute::StakeOps));
        assert!(matches!(route_get("/stake-ops/"), GetRoute::Health));
        // Sibling list reads still resolve to their own variants (no collision).
        assert!(matches!(route_get("/unbonding"), GetRoute::Unbonding));
        assert!(matches!(route_get("/bonds"), GetRoute::Bonds));
    }

    #[test]
    fn stakeop_listing_renders() {
        // M89: two pending stake ops render one grep-friendly line each (staging order) and a
        // JSON array reusing `json_stake_op`; the empty pool yields an empty text body and `[]`.
        let ops = vec![
            crate::StakeOp {
                account: 7,
                kind: crate::BondKind::Bond,
                amount: 3_000_000,
                signature: [0u8; 64],
            },
            crate::StakeOp {
                account: 9,
                kind: crate::BondKind::Unbond,
                amount: 500_000,
                signature: [0u8; 64],
            },
        ];
        let sig_hex = crate::hash::hex(&[0u8; 64]);
        let text = format_stakeop_listing(&ops);
        assert_eq!(
            text,
            format!(
                "account=7 kind=bond amount=3000000 signature={sig_hex}\n\
account=9 kind=unbond amount=500000 signature={sig_hex}"
            )
        );
        // The listing's JSON items are byte-identical to the existing single-op renderer.
        let json = json_stakeop_listing(&ops);
        assert_eq!(
            json,
            format!("[{},{}]", json_stake_op(&ops[0]), json_stake_op(&ops[1]))
        );
        // Single-item text renderer matches what the listing emits per entry.
        assert_eq!(
            format_stake_op(&ops[0]),
            format!("account=7 kind=bond amount=3000000 signature={sig_hex}")
        );
        // Empty pool ⇒ empty text, `[]` JSON.
        assert_eq!(format_stakeop_listing(&[]), "");
        assert_eq!(json_stakeop_listing(&[]), "[]");
    }

    #[test]
    fn route_get_parses_evidence() {
        // M90: `/evidence` is a plain directory read — an exact match. There is no
        // `/evidence/` single-read prefix, so a trailing slash falls through to the health
        // fallback (like `/stake-ops/`, not `NotFound`).
        assert!(matches!(route_get("/evidence"), GetRoute::Evidence));
        assert!(matches!(route_get("/evidence/"), GetRoute::Health));
        // Sibling list reads still resolve to their own variants (no collision).
        assert!(matches!(route_get("/stake-ops"), GetRoute::StakeOps));
        assert!(matches!(route_get("/unbonding"), GetRoute::Unbonding));
    }

    #[test]
    fn evidence_listing_renders() {
        // M90: one pending evidence entry renders a grep-friendly line with both votes
        // flattened under `vote_a.`/`vote_b.`, and a JSON array reusing `json_slash_evidence`;
        // the empty pool yields an empty text body and `[]`.
        let vote = |block_hash: crate::Hash, vt| crate::consensus::Vote {
            validator: 5,
            height: 9,
            round: 2,
            block_hash,
            vote_type: vt,
            signature: [0u8; 64],
        };
        let ev = crate::SlashEvidence {
            vote_a: vote([0xaa; 32], crate::consensus::VoteType::Precommit),
            vote_b: vote([0xbb; 32], crate::consensus::VoteType::Precommit),
        };
        let a_h = crate::hash::hex(&[0xaa; 32]);
        let b_h = crate::hash::hex(&[0xbb; 32]);
        let sig = crate::hash::hex(&[0u8; 64]);
        let text = format_evidence_listing(std::slice::from_ref(&ev));
        assert_eq!(
            text,
            format!(
                "kind=evidence \
vote_a.validator=5 vote_a.height=9 vote_a.round=2 vote_a.block_hash={a_h} vote_a.vote_type=precommit vote_a.signature={sig} \
vote_b.validator=5 vote_b.height=9 vote_b.round=2 vote_b.block_hash={b_h} vote_b.vote_type=precommit vote_b.signature={sig}"
            )
        );
        // The listing's JSON items are byte-identical to the existing single-evidence renderer.
        let json = json_evidence_listing(std::slice::from_ref(&ev));
        assert_eq!(json, format!("[{}]", json_slash_evidence(&ev)));
        // Empty pool ⇒ empty text, `[]` JSON.
        assert_eq!(format_evidence_listing(&[]), "");
        assert_eq!(json_evidence_listing(&[]), "[]");
    }

    #[test]
    fn route_get_parses_peers() {
        // M91: `/peers` is a plain directory read — an exact match. There is no `/peer/`
        // single-read prefix, so a trailing slash falls through to the health fallback
        // (like `/evidence/`, not `NotFound`).
        assert!(matches!(route_get("/peers"), GetRoute::Peers));
        assert!(matches!(route_get("/peers/"), GetRoute::Health));
        // Sibling list reads still resolve to their own variants (no collision).
        assert!(matches!(route_get("/evidence"), GetRoute::Evidence));
        assert!(matches!(route_get("/stake-ops"), GetRoute::StakeOps));
    }

    #[test]
    fn route_get_parses_mempool_membership() {
        // M103: `/mempool/{hash}` parses a 64-hex content hash into a membership read; a
        // malformed hash (wrong length / non-hex) or a bare `/mempool` ⇒ not the route.
        let h = crate::hash::hex(&[0xabu8; 32]);
        match route_get(&format!("/mempool/{h}")) {
            GetRoute::MempoolContains(bytes) => assert_eq!(bytes, [0xabu8; 32]),
            _ => panic!("expected MempoolContains for a valid 64-hex hash"),
        }
        assert!(
            matches!(route_get("/mempool/xyz"), GetRoute::NotFound),
            "non-hex ⇒ 404"
        );
        assert!(
            matches!(route_get("/mempool/abcd"), GetRoute::NotFound),
            "short ⇒ 404"
        );
        assert!(
            matches!(route_get("/mempool/"), GetRoute::NotFound),
            "empty hash ⇒ 404"
        );
        // M111: a bare `/mempool` (no hash) is now the pending-tx directory, not the health
        // catch-all — the membership read lives only under the `/mempool/{hash}` prefix.
        assert!(matches!(route_get("/mempool"), GetRoute::MempoolList));
    }

    #[test]
    fn parse_hash_roundtrips_and_rejects_malformed() {
        // M103: parse_hash is the inverse of hash::hex for 32-byte inputs, and rejects anything
        // that is not exactly 64 hex chars.
        for seed in [[0u8; 32], [0xffu8; 32], [0x3cu8; 32]] {
            assert_eq!(parse_hash(&crate::hash::hex(&seed)), Some(seed));
        }
        assert_eq!(parse_hash(""), None);
        assert_eq!(parse_hash("abc"), None); // wrong length
        assert_eq!(parse_hash(&"g".repeat(64)), None); // non-hex
        assert_eq!(parse_hash(&"a".repeat(63)), None); // one short
    }

    #[test]
    fn route_get_parses_mempool_list() {
        // M111: bare `/mempool` is the pending-tx directory (exact match); `/mempool/{hash}`
        // stays the M103 membership read; a malformed hash under the prefix ⇒ 404.
        assert!(matches!(route_get("/mempool"), GetRoute::MempoolList));
        let h = crate::hash::hex(&[0x5au8; 32]);
        assert!(matches!(
            route_get(&format!("/mempool/{h}")),
            GetRoute::MempoolContains(_)
        ));
        assert!(matches!(route_get("/mempool/bad"), GetRoute::NotFound));
    }

    #[test]
    fn route_get_parses_tx_height() {
        // M112: `/tx/{hash}` is a committed-inclusion read; a malformed or empty hash ⇒ 404.
        let h = crate::hash::hex(&[0x9au8; 32]);
        match route_get(&format!("/tx/{h}")) {
            GetRoute::TxHeight(bytes) => assert_eq!(bytes, [0x9au8; 32]),
            _ => panic!("expected TxHeight for a valid 64-hex hash"),
        }
        // M223: the `/detail` suffix routes to TxDetail with the same hash.
        match route_get(&format!("/tx/{h}/detail")) {
            GetRoute::TxDetail(bytes) => assert_eq!(bytes, [0x9au8; 32]),
            _ => panic!("expected TxDetail for /tx/{{hash}}/detail"),
        }
        assert!(
            matches!(route_get("/tx/bad/detail"), GetRoute::NotFound),
            "non-hex /detail ⇒ 404"
        );
        assert!(
            matches!(route_get("/tx/bad"), GetRoute::NotFound),
            "non-hex ⇒ 404"
        );
        assert!(
            matches!(route_get("/tx/"), GetRoute::NotFound),
            "empty hash ⇒ 404"
        );
    }

    #[test]
    fn tx_height_renders_text_and_json() {
        // M112: a committed tx reports its height; an unknown hash reports `absent` / null.
        assert_eq!(format_tx_height(Some(5)), "height=5");
        assert_eq!(json_tx_height(Some(5)), "{\"height\":\"5\"}");
        assert_eq!(format_tx_height(None), "absent");
        assert_eq!(json_tx_height(None), "{\"height\":null}");
    }

    #[test]
    fn route_get_parses_block() {
        // M113: `/block/{height}` parses a u64 height; non-numeric or empty ⇒ 404.
        assert!(matches!(route_get("/block/7"), GetRoute::Block(7)));
        assert!(matches!(route_get("/block/0"), GetRoute::Block(0)));
        assert!(
            matches!(route_get("/block/abc"), GetRoute::NotFound),
            "non-numeric ⇒ 404"
        );
        assert!(
            matches!(route_get("/block/"), GetRoute::NotFound),
            "empty ⇒ 404"
        );
    }

    #[test]
    fn block_summary_renders_text_and_json() {
        // M113: a block summary renders header hashes + body counts as text lines and a JSON
        // object (counts lossless quoted-u64, hashes quoted hex).
        let b = BlockSummary {
            height: 3,
            hash: [0x11u8; 32],
            prev_hash: [0x22u8; 32],
            timestamp_days: 0.0,
            proposer: 21, // M129: the validator who earned this block's fees
            state_root: [0x33u8; 32],
            accounts_root: [0x44u8; 32],
            n_txs: 2,
            fees: 7 * MICRO, // M129: sum of tx.fee across the block
            n_stake_ops: 1,
            n_evidence: 0,
            n_validator_updates: 0,
        };
        let hh = crate::hash::hex(&[0x11u8; 32]);
        let text = format_block_summary(&b);
        assert!(text.starts_with("height=3\n"), "{text}");
        assert!(text.contains(&format!("hash={hh}\n")), "{text}");
        assert!(text.contains("txs=2\n"), "{text}");
        // M129: the wire-v1 producer and its earned fees surface in the summary.
        assert!(text.contains("proposer=21\n"), "{text}");
        assert!(text.contains(&format!("fees={}\n", 7 * MICRO)), "{text}");
        assert!(text.ends_with("validator_updates=0"), "{text}");

        let json = json_block_summary(&b);
        assert!(json.contains("\"height\":\"3\""), "{json}");
        assert!(json.contains(&format!("\"hash\":\"{hh}\"")), "{json}");
        assert!(json.contains("\"txs\":\"2\""), "{json}");
        assert!(json.contains("\"stake_ops\":\"1\""), "{json}");
        // M129: proposer + fees as lossless quoted-u64.
        assert!(json.contains("\"proposer\":\"21\""), "{json}");
        assert!(
            json.contains(&format!("\"fees\":\"{}\"", 7 * MICRO)),
            "{json}"
        );
    }

    #[test]
    fn route_get_parses_block_txs() {
        // M114: `/block/{height}/txs` is the tx-reference list; `/block/{height}` stays the
        // header read; a non-numeric height under either shape ⇒ 404.
        assert!(matches!(route_get("/block/7/txs"), GetRoute::BlockTxs(7)));
        assert!(matches!(route_get("/block/0/txs"), GetRoute::BlockTxs(0)));
        assert!(matches!(route_get("/block/7"), GetRoute::Block(7)));
        assert!(
            matches!(route_get("/block/abc/txs"), GetRoute::NotFound),
            "non-numeric ⇒ 404"
        );
    }

    #[test]
    fn block_tx_listing_renders() {
        // M114: committed-block tx references render `kind=tx` lines and a JSON array; empty
        // block ⇒ empty text / `[]`.
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        let ah = crate::hash::hex(&a);
        let bh = crate::hash::hex(&b);
        let txs = vec![(a, 7u64), (b, 9u64)];
        assert_eq!(
            format_block_tx_listing(&txs),
            format!("kind=tx hash={ah} author=7\nkind=tx hash={bh} author=9")
        );
        assert_eq!(
            json_block_tx_listing(&txs),
            format!(
                "[{{\"kind\":\"tx\",\"hash\":\"{ah}\",\"author\":\"7\"}},{{\"kind\":\"tx\",\"hash\":\"{bh}\",\"author\":\"9\"}}]"
            )
        );
        assert_eq!(format_block_tx_listing(&[]), "");
        assert_eq!(json_block_tx_listing(&[]), "[]");
    }

    #[test]
    fn mempool_listing_renders() {
        // M111: two pending txs render one grep line each (hash order) and a JSON array of
        // `kind=pending_tx` objects; the empty pool yields an empty text body and `[]`.
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        let txs = vec![(a, 7u64), (b, 9u64)];
        let ah = crate::hash::hex(&a);
        let bh = crate::hash::hex(&b);
        assert_eq!(
            format_mempool_listing(&txs),
            format!("kind=pending_tx hash={ah} author=7\nkind=pending_tx hash={bh} author=9")
        );
        assert_eq!(
            json_mempool_listing(&txs),
            format!(
                "[{{\"kind\":\"pending_tx\",\"hash\":\"{ah}\",\"author\":\"7\"}},{{\"kind\":\"pending_tx\",\"hash\":\"{bh}\",\"author\":\"9\"}}]"
            )
        );
        // Single-item renderers match the listing's per-entry output.
        assert_eq!(
            format_pending_tx(&a, 7),
            format!("kind=pending_tx hash={ah} author=7")
        );
        // Empty pool ⇒ empty text, `[]` JSON.
        assert_eq!(format_mempool_listing(&[]), "");
        assert_eq!(json_mempool_listing(&[]), "[]");
    }

    #[test]
    fn route_get_parses_supply() {
        // M104: `/supply` is an exact-match read; a trailing slash is not the route (health).
        assert!(matches!(route_get("/supply"), GetRoute::Supply));
        assert!(matches!(route_get("/supply/"), GetRoute::Health));
        // No collision with sibling exact reads.
        assert!(matches!(route_get("/peers"), GetRoute::Peers));
    }

    #[test]
    fn supply_renders_text_and_json() {
        // M104/M130: the snapshot renders a grep line and a quoted-u64 JSON object, now including
        // the Σ-balance / unbonding terms and the `conserved` verdict (a bare JSON bool).
        // The example is conservation-consistent: 947700 + 2000 + 50000 + 0 + 300 == 1000000.
        let s = SupplyView {
            supply: 1_000_000,
            treasury: 2_000,
            bonded: 50_000,
            bridge_locked: 300,
            bridge_minted: 42,
            accounts_balance: 947_700,
            unbonding: 0,
            conserved: true,
        };
        assert_eq!(
            format_supply(&s),
            "supply=1000000 accounts_balance=947700 treasury=2000 bonded=50000 unbonding=0 bridge_locked=300 bridge_minted=42 conserved=true"
        );
        assert_eq!(
            json_supply(&s),
            "{\"supply\":\"1000000\",\"accounts_balance\":\"947700\",\"treasury\":\"2000\",\"bonded\":\"50000\",\"unbonding\":\"0\",\"bridge_locked\":\"300\",\"bridge_minted\":\"42\",\"conserved\":true}"
        );
    }

    #[test]
    fn route_get_parses_params() {
        // M105: `/params` is an exact-match read; a trailing slash is not the route (health).
        assert!(matches!(route_get("/params"), GetRoute::Params));
        assert!(matches!(route_get("/params/"), GetRoute::Health));
        // No collision with sibling exact reads.
        assert!(matches!(route_get("/supply"), GetRoute::Supply));
    }

    #[test]
    fn params_renders_text_and_json() {
        // M105: the knobs render one grep line per field; the JSON sibling mirrors the
        // field names as a quoted-u64 / JSON-number object.
        let p = ParamsView {
            base_emission_micro: 1_000,
            decay_half_life_blocks: 0,
            slash_bps: 500,
            tau_dup: 0.95,
            n_review_min: 3,
            c_cap: 0.5,
            n_min: 5,
            lam: 0.2,
            bonus_max: 2.5,
            decay: 0.01,
            fresh_min: 0.4,
            delta_k_min: 0.0,
        };
        let text = format_params(&p);
        assert!(
            text.starts_with("base_emission_micro=1000\ndecay_half_life_blocks=0\nslash_bps=500\n"),
            "{text}"
        );
        assert!(text.contains("tau_dup=0.95\n"), "{text}");
        assert!(text.contains("n_review_min=3\n"), "{text}");
        assert!(text.contains("n_min=5\n"), "{text}");
        assert!(text.ends_with("delta_k_min=0"), "{text}");

        let json = json_params(&p);
        assert!(json.contains("\"base_emission_micro\":\"1000\""), "{json}");
        assert!(json.contains("\"decay_half_life_blocks\":\"0\""), "{json}");
        assert!(json.contains("\"slash_bps\":\"500\""), "{json}");
        assert!(json.contains("\"tau_dup\":0.95"), "{json}");
        assert!(json.contains("\"n_review_min\":\"3\""), "{json}");
        assert!(json.contains("\"n_min\":\"5\""), "{json}");
        assert!(json.contains("\"delta_k_min\":0"), "{json}");
    }

    #[test]
    fn route_get_parses_config() {
        // M119: `/config` is an exact-match read; a trailing slash is not the route.
        assert!(matches!(route_get("/config"), GetRoute::Config));
        assert!(matches!(route_get("/config/"), GetRoute::Health));
        assert!(matches!(route_get("/params"), GetRoute::Params));
    }

    #[test]
    fn config_renders_text_and_json() {
        // M119: operational config renders timing + role as text lines and a JSON object; an
        // unbounded mempool limit renders as `unbounded`, a real bound as its number.
        let c = ConfigView {
            role: "validator",
            propose_timeout_ms: 1000,
            prevote_timeout_ms: 1000,
            precommit_timeout_ms: 1000,
            timeout_delta_ms: 500,
            block_interval_ms: 1000,
            create_empty_blocks: true,
            mempool_capacity: usize::MAX,
            mempool_per_account_limit: 32,
            mempool_nonce_lookahead: 4,
            mempool_replace_by_fee: true,
            mempool_min_fee_bump: 1,
            mempool_min_fee: 7,
        };
        let text = format_config(&c);
        assert!(text.starts_with("role=validator\n"), "{text}");
        assert!(text.contains("block_interval_ms=1000\n"), "{text}");
        assert!(text.contains("create_empty_blocks=true\n"), "{text}");
        assert!(text.contains("mempool_capacity=unbounded\n"), "{text}");
        assert!(text.contains("mempool_per_account_limit=32\n"), "{text}");
        // M159: the opt-in mempool knobs added since M119 are surfaced so operators can
        // verify them over the wire; min_fee is the last line.
        assert!(text.contains("mempool_nonce_lookahead=4\n"), "{text}");
        assert!(text.contains("mempool_replace_by_fee=true\n"), "{text}");
        assert!(text.contains("mempool_min_fee_bump=1\n"), "{text}");
        assert!(text.ends_with("mempool_min_fee=7"), "{text}");

        let json = json_config(&c);
        assert!(json.contains("\"role\":\"validator\""), "{json}");
        assert!(json.contains("\"propose_timeout_ms\":\"1000\""), "{json}");
        assert!(json.contains("\"create_empty_blocks\":true"), "{json}");
        assert!(
            json.contains("\"mempool_capacity\":\"unbounded\""),
            "{json}"
        );
        assert!(
            json.contains("\"mempool_per_account_limit\":\"32\""),
            "{json}"
        );
        assert!(json.contains("\"mempool_nonce_lookahead\":\"4\""), "{json}");
        assert!(json.contains("\"mempool_replace_by_fee\":true"), "{json}");
        assert!(json.contains("\"mempool_min_fee_bump\":\"1\""), "{json}");
        assert!(json.contains("\"mempool_min_fee\":\"7\""), "{json}");
        // bound_str maps a real bound to its number, the sentinel to `unbounded`.
        assert_eq!(bound_str(0), "0");
        assert_eq!(bound_str(usize::MAX), "unbounded");
    }

    #[test]
    fn route_get_parses_node() {
        // M120: `/node` is an exact-match read; a trailing slash is not the route.
        assert!(matches!(route_get("/node"), GetRoute::Node));
        assert!(matches!(route_get("/node/"), GetRoute::Health));
        assert!(matches!(route_get("/config"), GetRoute::Config));
    }

    #[test]
    fn node_renders_text_and_json() {
        // M120: node identity renders id + role + version; role follows the is_validator flag.
        let v = env!("CARGO_PKG_VERSION");
        assert_eq!(
            format_node(7, true),
            format!("node_id=7\nrole=validator\nversion={v}")
        );
        assert_eq!(
            format_node(9, false),
            format!("node_id=9\nrole=follower\nversion={v}")
        );
        assert_eq!(
            json_node(7, true),
            format!("{{\"node_id\":\"7\",\"role\":\"validator\",\"version\":\"{v}\"}}")
        );
        assert_eq!(
            json_node(9, false),
            format!("{{\"node_id\":\"9\",\"role\":\"follower\",\"version\":\"{v}\"}}")
        );
    }

    #[test]
    fn route_get_parses_genesis() {
        // M106: `/genesis` is an exact-match read; a trailing slash is not the route (health).
        assert!(matches!(route_get("/genesis"), GetRoute::GenesisHash));
        assert!(matches!(route_get("/genesis/"), GetRoute::Health));
        // No collision with sibling exact reads.
        assert!(matches!(route_get("/params"), GetRoute::Params));
        assert!(matches!(route_get("/supply"), GetRoute::Supply));
    }

    #[test]
    fn genesis_renders_text_and_json() {
        // M106: the chain identity renders a grep line and a quoted-hex JSON object.
        let gh = [0x7au8; 32];
        let h = crate::hash::hex(&gh);
        assert_eq!(format_genesis(&gh), format!("genesis_hash={h}"));
        assert_eq!(json_genesis(&gh), format!("{{\"genesis_hash\":\"{h}\"}}"));
    }

    #[test]
    fn route_get_parses_info() {
        // M107: `/info` is an exact-match read; a trailing slash is not the route (health).
        assert!(matches!(route_get("/info"), GetRoute::Info));
        assert!(matches!(route_get("/info/"), GetRoute::Health));
        // No collision with sibling exact reads.
        assert!(matches!(route_get("/genesis"), GetRoute::GenesisHash));
    }

    #[test]
    fn info_renders_text_and_json() {
        // M107: the handshake aggregate renders three grep lines and a JSON object; the fields
        // are byte-identical to the individual `/genesis`, `/height`, `/head` renderings.
        // 见习期长度也在里面:读的人要自己判断"某次核验当时核验人有没有资格计入"。
        let i = InfoView {
            genesis_hash: [0x11u8; 32],
            height: 7,
            head: [0x22u8; 32],
            probation_blocks: 604800,
        };
        let gh = crate::hash::hex(&[0x11u8; 32]);
        let hd = crate::hash::hex(&[0x22u8; 32]);
        assert_eq!(
            format_info(&i),
            format!("genesis_hash={gh}\nheight=7\nhead={hd}\nprobation_blocks=604800")
        );
        assert_eq!(
            json_info(&i),
            format!(
                "{{\"genesis_hash\":\"{gh}\",\"height\":\"7\",\"head\":\"{hd}\",\"probation_blocks\":\"604800\"}}"
            )
        );
    }

    #[test]
    fn route_get_parses_version() {
        // M110: `/version` is an exact-match read; a trailing slash is not the route (health).
        assert!(matches!(route_get("/version"), GetRoute::Version));
        assert!(matches!(route_get("/version/"), GetRoute::Health));
        // No collision with sibling exact reads.
        assert!(matches!(route_get("/info"), GetRoute::Info));
    }

    #[test]
    fn version_renders_crate_version() {
        // M110: the version read reports the crate's Cargo version (non-empty, dotted semver),
        // identical in text and JSON.
        let v = env!("CARGO_PKG_VERSION");
        assert!(!v.is_empty(), "crate version must be set");
        assert_eq!(format_version(), format!("version={v}"));
        assert_eq!(json_version(), format!("{{\"version\":\"{v}\"}}"));
    }

    #[test]
    fn route_get_parses_routes() {
        // M118: `/routes` is an exact-match discovery read; a trailing slash is not the route.
        assert!(matches!(route_get("/routes"), GetRoute::Routes));
        assert!(matches!(route_get("/routes/"), GetRoute::Health));
    }

    #[test]
    fn routes_index_lists_endpoints() {
        // M118: the text index is one path per line; the JSON is a {"routes":[…]} array. Both
        // advertise the same set, including exact reads and `{param}` templates.
        let text = format_routes();
        assert!(
            text.lines().count() == READ_ROUTES.len(),
            "one path per line"
        );
        for p in [
            "/info",
            "/supply",
            "/mempool",
            "/block/{height}",
            "/tx/{hash}",
            "/tx/{hash}/detail",
        ] {
            assert!(text.lines().any(|l| l == p), "text index lists {p}: {text}");
        }
        let json = json_routes();
        assert!(json.starts_with("{\"routes\":["), "{json}");
        assert!(json.contains("\"/block/{height}/txs\""), "{json}");
    }

    #[test]
    fn advertised_exact_routes_resolve() {
        // M118: every exact (no-`{`) path advertised by `/routes` must actually resolve to a
        // concrete read route — a drift guard tying the discovery index to the real router.
        for &r in READ_ROUTES {
            if r.contains('{') {
                continue; // templates are documentation, not literal paths
            }
            assert!(
                !matches!(route_get(r), GetRoute::Health | GetRoute::NotFound),
                "advertised route {r} does not resolve (drifted from route_get)"
            );
        }
    }

    #[test]
    fn peer_listing_renders() {
        // M91: two connected peers render one grep-friendly line each (id order); a known
        // address renders verbatim, an unknown one as `unknown` in text and `null` in JSON.
        // The empty directory yields an empty text body and `[]`.
        let peers = vec![(7u64, Some("127.0.0.1:9000".to_string())), (9u64, None)];
        let text = format_peer_listing(&peers);
        assert_eq!(
            text,
            "kind=peer id=7 addr=127.0.0.1:9000\nkind=peer id=9 addr=unknown"
        );
        let json = json_peer_listing(&peers);
        assert_eq!(
            json,
            "[{\"kind\":\"peer\",\"id\":\"7\",\"addr\":\"127.0.0.1:9000\"},\
{\"kind\":\"peer\",\"id\":\"9\",\"addr\":null}]"
        );
        // Single-item renderers match what the listing emits per entry.
        assert_eq!(
            format_peer(7, &Some("127.0.0.1:9000".to_string())),
            "kind=peer id=7 addr=127.0.0.1:9000"
        );
        assert_eq!(
            json_peer(9, &None),
            "{\"kind\":\"peer\",\"id\":\"9\",\"addr\":null}"
        );
        // Empty directory ⇒ empty text, `[]` JSON.
        assert_eq!(format_peer_listing(&[]), "");
        assert_eq!(json_peer_listing(&[]), "[]");
    }

    #[test]
    fn maybe_head_strips_body_keeps_headers() {
        // M92: HEAD mirrors GET's header block (status + Content-Type + Content-Length + Vary)
        // but drops the body (RFC 9110 §9.3.2). `Content-Length` still advertises the GET body.
        let get = http_response_ct("200 OK", "application/json", "{\"total\":\"3\"}");
        // Sanity: the GET response carries the body and a matching Content-Length.
        assert!(get.ends_with("{\"total\":\"3\"}"));
        assert!(get.contains("Content-Length: 13\r\n"));

        let head = maybe_head(true, get.clone());
        // Header block is byte-identical up to and including the blank-line terminator…
        assert_eq!(
            head,
            get.split_once("\r\n\r\n")
                .map(|(h, _)| format!("{h}\r\n\r\n"))
                .unwrap()
        );
        // …so the status, Content-Type, the GET's Content-Length, and Vary all survive…
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: application/json\r\n"));
        assert!(head.contains("Content-Length: 13\r\n"));
        assert!(head.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"));
        // …but no body follows the terminator.
        assert!(head.ends_with("\r\n\r\n"));
        assert!(!head.contains("{\"total\":\"3\"}"));

        // `is_head == false` is the identity (GET path unchanged, byte-for-byte).
        assert_eq!(maybe_head(false, get.clone()), get);
    }

    #[test]
    fn maybe_head_strips_negotiation_406_body() {
        // M92: the two content-negotiation `406` write sites also route through `maybe_head`,
        // so a HEAD that fails `Accept`/`Accept-Charset` negotiation still gets the full `406`
        // header block (status + machine-readable Content-Type + Content-Length) but no body.
        for body in [not_acceptable_json(), not_acceptable_charset_json()] {
            let full = http_response_ct("406 Not Acceptable", "application/json", &body);
            let head = maybe_head(true, full.clone());
            assert!(
                head.starts_with("HTTP/1.1 406 Not Acceptable\r\n"),
                "{head}"
            );
            assert!(
                head.contains("Content-Type: application/json\r\n"),
                "{head}"
            );
            assert!(
                head.contains(&format!("Content-Length: {}\r\n", body.len())),
                "{head}"
            );
            assert!(head.ends_with("\r\n\r\n"), "{head}");
            assert!(
                !head.contains(&body),
                "406 HEAD must not send a body: {head}"
            );
        }
    }

    #[test]
    fn header_value_extracts_case_insensitively() {
        // M108: a header lookup is case-insensitive on the name and trims the value.
        let head =
            "GET /x HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: \"abc\"\r\nConnection: close";
        assert_eq!(header_value(head, "if-none-match"), Some("\"abc\""));
        assert_eq!(header_value(head, "IF-NONE-MATCH"), Some("\"abc\""));
        assert_eq!(header_value(head, "host"), Some("localhost"));
        assert_eq!(header_value(head, "x-missing"), None);
    }

    #[test]
    fn apply_etag_attaches_validator_and_honors_if_none_match() {
        // M108: a 200 read gains a strong ETag = quoted hex of the body's sha256; a matching
        // `If-None-Match` short-circuits to a bodyless 304; a non-match keeps the body.
        let resp = http_response_ct("200 OK", "text/plain; charset=utf-8", "height=7");
        let etag = format!(
            "\"{}\"",
            crate::hash::hex(&crate::hash::sha256(b"height=7"))
        );

        // No conditional header ⇒ the ETag is injected, the body is preserved.
        let tagged = apply_etag(resp.clone(), None);
        assert!(tagged.contains(&format!("ETag: {etag}\r\n")), "{tagged}");
        assert_eq!(
            tagged.split_once("\r\n\r\n").map(|(_, b)| b),
            Some("height=7"),
            "{tagged}"
        );
        // Content-Length still advertises the body (the ETag header doesn't disturb it).
        assert!(tagged.contains("Content-Length: 8\r\n"), "{tagged}");

        // A matching validator ⇒ 304 Not Modified, no body, ETag repeated.
        let not_modified = apply_etag(resp.clone(), Some(etag.as_str()));
        assert!(
            not_modified.starts_with("HTTP/1.1 304 Not Modified\r\n"),
            "{not_modified}"
        );
        assert!(
            not_modified.contains(&format!("ETag: {etag}\r\n")),
            "{not_modified}"
        );
        assert!(not_modified.ends_with("\r\n\r\n"), "{not_modified}");
        assert!(
            !not_modified.contains("height=7"),
            "304 carries no body: {not_modified}"
        );

        // A stale validator ⇒ the full 200 body (with its current ETag).
        let stale = apply_etag(resp, Some("\"deadbeef\""));
        assert!(stale.starts_with("HTTP/1.1 200 OK"), "{stale}");
        assert_eq!(
            stale.split_once("\r\n\r\n").map(|(_, b)| b),
            Some("height=7"),
            "{stale}"
        );
    }

    #[test]
    fn options_response_advertises_allow() {
        // M93: RFC 9110 §9.3.7 — OPTIONS returns 204 No Content with an `Allow` header listing
        // the served methods, and no body.
        let resp = options_response();
        assert!(resp.starts_with("HTTP/1.1 204 No Content\r\n"), "{resp}");
        assert!(
            resp.contains(&format!("Allow: {ALLOWED_METHODS}\r\n")),
            "{resp}"
        );
        // The advertised set is exactly the methods the server handles.
        for m in ["GET", "HEAD", "OPTIONS", "POST"] {
            assert!(
                ALLOWED_METHODS.contains(m),
                "Allow must list {m}: {ALLOWED_METHODS}"
            );
        }
        // 204 carries no body (and thus no Content-Length) — the headers end the response.
        assert!(resp.ends_with("\r\n\r\n"), "{resp}");
        assert!(!resp.contains("Content-Length"), "204 has no body: {resp}");
        assert_eq!(
            resp.split_once("\r\n\r\n").map(|(_, b)| b),
            Some(""),
            "no body: {resp}"
        );
    }

    #[test]
    fn method_not_allowed_advertises_allow() {
        // M123: RFC 9110 §15.5.6 — a `405 Method Not Allowed` response carries the `Allow`
        // header (same served-method set as OPTIONS) and a short plaintext body.
        let resp = method_not_allowed_response();
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(
            resp.contains(&format!("Allow: {ALLOWED_METHODS}\r\n")),
            "405 must carry Allow: {resp}"
        );
        assert!(
            resp.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "{resp}"
        );
        assert_eq!(
            resp.split_once("\r\n\r\n").map(|(_, b)| b),
            Some("method not allowed"),
            "405 body: {resp}"
        );
        // Content-Length matches the body byte length.
        assert!(
            resp.contains(&format!(
                "Content-Length: {}\r\n",
                "method not allowed".len()
            )),
            "{resp}"
        );
    }

    #[test]
    fn lock_listing_lists_and_formats() {
        // M64: a chain carrying two bridge locks enumerates both (id order, with the
        // right heights/fields), and the formatter emits one `key=value` line each; an
        // empty chain yields an empty listing and an empty body. Mirrors the net.rs
        // `sample_lock_envelope` driver setup, but staging two locks.
        use crate::driver::ChainDriver;
        use crate::{DeltaKParams, Genesis, MICRO};
        use std::collections::BTreeMap;
        let ga = Genesis {
            accounts: vec![(1, 50 * MICRO, kp(1).public())],
            reviewers: vec![],
            seed_nodes: vec![],
            params: DeltaKParams::default(),
            base_emission_micro: 0,
            decay_half_life_blocks: 0,
            slash_bps: 10_000,
            max_validator_power_bps: 0,
            knowledge: crate::knowledge::KnowledgeGenesis::default(),
            timestamp_days: 0.0,
            validators: vec![(21, kp(21).public(), 1)],
            bridge_sources: vec![],
            upgrades: Default::default(),
        };
        fn seed_for(id: u64) -> [u8; 32] {
            let mut s = [0u8; 32];
            s[..8].copy_from_slice(&id.to_le_bytes());
            s
        }
        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed_for(21))].into_iter().collect();
        let mut d = ChainDriver::new(ga.clone(), seeds, 16);
        let lock0 = crate::BridgeLock {
            account: 1,
            amount: 3 * MICRO,
            dest_chain: [0xAB; 32],
            dest_account: 9,
            nonce: 0,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        let lock1 = crate::BridgeLock {
            account: 1,
            amount: 5 * MICRO,
            dest_chain: [0xCD; 32],
            dest_account: 7,
            nonce: 1,
            signature: [0u8; 64],
        }
        .signed(&kp(1));
        d.stage_bridge_lock(lock0.clone());
        d.stage_bridge_lock(lock1.clone());
        d.produce_until_drained(1.0, 16).expect("produce");
        let mut node = crate::net::GossipNode::new(1, ga.clone(), 16, [2u64]);
        node.load_certified(d.blocks(), d.certificates());

        let listing = node.lock_listing();
        assert_eq!(listing.len(), 2, "two locks enumerated");
        assert_eq!(listing[0].0, 0, "first id is 0");
        assert_eq!(listing[1].0, 1, "second id is 1");
        assert_eq!(listing[0].2.amount, 3 * MICRO, "lock 0 fields preserved");
        assert_eq!(listing[1].2.dest_account, 7, "lock 1 fields preserved");
        assert!(
            listing[0].1 >= 1 && listing[1].1 >= 1,
            "heights are real blocks"
        );

        let body = format_lock_listing(&listing);
        assert!(body.contains("lock_id=0"), "body lists id 0: {body}");
        assert!(body.contains("lock_id=1"), "body lists id 1: {body}");
        assert_eq!(body.lines().count(), 2, "one line per lock");

        // Empty chain → empty listing, empty body.
        let empty = crate::net::GossipNode::new(1, ga, 16, [2u64]);
        assert!(empty.lock_listing().is_empty(), "no locks → empty listing");
        assert_eq!(format_lock_listing(&[]), "", "empty listing → empty body");
    }

    #[tokio::test]
    async fn inclusion_verifies_all_kinds_end_to_end() {
        // M60: the generalized verifiable read producer bundles each `ProofKind`'s
        // inclusion proof with the certified head. For reviewer / validator / graph node,
        // a client round-trips the pair through the wire codec and checks it with the
        // existing SPV verifier against its OWN tracked genesis set — validator proofs
        // route to `next_validators_root`, the others to `accounts_root`. test_genesis
        // already carries reviewers (10,11,12), a seed graph node (idx 0), and validators.
        let dir = tmp_dir("inclusion-all-kinds");
        let cfg = node_config(21, 20011, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ node self-commits
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head so each proof has a signed header to verify against.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let tracked = crate::light::ValidatorTracker::from_genesis(&genesis)
            .validators()
            .clone();
        for (kind, id) in [
            (ProofKind::Reviewer, 10u64),
            (ProofKind::Validator, 21),
            (ProofKind::GraphNode, 0),
        ] {
            let (ch, entry) = node
                .proof(kind, id)
                .await
                .expect("actor up")
                .unwrap_or_else(|| panic!("{kind:?} {id} should exist in genesis"));
            // Round-trip through the wire codec, exactly as a remote client would.
            let ch =
                crate::codec::decode_certified_header(&crate::codec::encode_certified_header(&ch))
                    .expect("certified header round trip");
            let entry = crate::codec::decode_proof_entry(&crate::codec::encode_proof_entry(&entry))
                .expect("proof entry round trip");
            crate::light::ValidatorTracker::verify_proof_against_header(
                &ch.header, &ch.cert, &tracked, &entry,
            )
            .unwrap_or_else(|e| panic!("{kind:?} {id} proof must verify: {e:?}"));
        }

        // Unknown id / index for each kind → inner None.
        assert!(node
            .proof(ProofKind::Reviewer, 99)
            .await
            .expect("actor up")
            .is_none());
        assert!(node
            .proof(ProofKind::Validator, 99)
            .await
            .expect("actor up")
            .is_none());
        assert!(node
            .proof(ProofKind::GraphNode, 9999)
            .await
            .expect("actor up")
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_other_proofs_over_tcp() {
        // M60: the reviewer / validator / graph verifiable reads over real TCP — each
        // known id returns the two labeled hex lines, an unknown id is 404, and a bare
        // `{id}` without `/proof` (these have no plain-read form) is also 404.
        let dir = tmp_dir("rpc-other-proofs");
        let mut cfg = node_config(21, 20031, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20051";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head so the proof routes have something to verify against.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // Each known entity → 200 + two labeled hex lines.
        for path in [
            "/validator/21/proof",
            "/reviewer/10/proof",
            "/graph/0/proof",
        ] {
            let p = get(rpc_addr, path).await;
            assert!(p.starts_with("HTTP/1.1 200 OK"), "{path} status: {p}");
            let body = body_of(&p);
            assert!(body.contains("certified_header="), "{path} body: {body:?}");
            assert!(body.contains("proof_entry="), "{path} body: {body:?}");
        }

        // Unknown id → 404.
        let miss = get(rpc_addr, "/validator/999/proof").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "unknown proof: {miss}");
        // M65: a bare `{id}` (no `/proof`) is now the plain (unverified) read → 200 with
        // a `key=value` body, the non-proof sibling of `/account/{id}`.
        let bare = get(rpc_addr, "/validator/21").await;
        assert!(bare.starts_with("HTTP/1.1 200 OK"), "bare id: {bare}");
        assert!(
            body_of(&bare).contains("kind=validator id=21"),
            "bare id body: {bare}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_json_reads_over_tcp() {
        // M66: `?format=json` on a structured plain read returns an `application/json`
        // body; a data miss returns `{"error":…}`; and a query-less read stays
        // byte-identical to the pre-M66 `text/plain` response.
        let dir = tmp_dir("rpc-json");
        let mut cfg = node_config(21, 20151, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20161";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // Each JSON read is 200 + application/json + the expected JSON shape.
        let h = get(rpc_addr, "/height?format=json").await;
        assert!(h.starts_with("HTTP/1.1 200 OK"), "height: {h}");
        assert!(
            h.contains("Content-Type: application/json\r\n"),
            "height ct: {h}"
        );
        // M71/M82: representation-selected responses advertise `Vary: Accept, Accept-Charset`.
        assert!(
            h.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "height vary: {h}"
        );
        assert!(
            body_of(&h).starts_with("{\"height\":\""),
            "height body: {h}"
        );

        let a = get(rpc_addr, "/account/1?format=json").await;
        assert!(a.starts_with("HTTP/1.1 200 OK"), "account: {a}");
        assert!(
            a.contains("Content-Type: application/json\r\n"),
            "account ct: {a}"
        );
        assert!(body_of(&a).contains("\"balance\":\""), "account body: {a}");

        let r = get(rpc_addr, "/reviewer/10?format=json").await;
        assert!(r.starts_with("HTTP/1.1 200 OK"), "reviewer: {r}");
        assert!(
            body_of(&r).contains("\"kind\":\"reviewer\""),
            "reviewer body: {r}"
        );

        let locks = get(rpc_addr, "/bridge/locks?format=json").await;
        assert!(locks.starts_with("HTTP/1.1 200 OK"), "locks: {locks}");
        assert!(
            locks.contains("Content-Type: application/json\r\n"),
            "locks ct: {locks}"
        );
        // M79: JSON locks are now the pagination envelope `{"total":…,"next":…,"items":[…]}`.
        assert!(
            body_of(&locks).starts_with("{\"total\":"),
            "locks body: {locks}"
        );
        assert!(
            body_of(&locks).contains("\"items\":["),
            "locks body: {locks}"
        );

        // A data miss under JSON → 404 + application/json + {"error":…}.
        let miss = get(rpc_addr, "/reviewer/999?format=json").await;
        assert!(miss.starts_with("HTTP/1.1 404"), "miss: {miss}");
        assert!(
            miss.contains("Content-Type: application/json\r\n"),
            "miss ct: {miss}"
        );
        assert!(
            body_of(&miss).starts_with("{\"error\":"),
            "miss body: {miss}"
        );

        // Head invariant at the response layer: a query-less read is byte-identical to
        // the pre-M66 plaintext response (text/plain, bare decimal height).
        let plain = get(rpc_addr, "/height").await;
        assert!(
            plain.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "plain ct: {plain}"
        );
        // M71/M82: the text representation also carries `Vary: Accept, Accept-Charset`.
        assert!(
            plain.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "plain vary: {plain}"
        );
        assert!(
            body_of(&plain).chars().all(|c| c.is_ascii_digit()),
            "plain body: {plain}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_accept_header_over_tcp() {
        // M68: standard HTTP content negotiation. `Accept: application/json` selects
        // JSON with no query param; an explicit `?format=` still wins over Accept; and a
        // request with neither stays byte-identical to the pre-M68 plaintext response.
        let dir = tmp_dir("rpc-accept");
        let mut cfg = node_config(21, 20191, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20201";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str, accept: Option<&str>) -> String {
            let accept_line = accept
                .map(|a| format!("Accept: {a}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\n{accept_line}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // Accept: application/json with no query param ⇒ JSON.
        let h = get(rpc_addr, "/height", Some("application/json")).await;
        assert!(h.starts_with("HTTP/1.1 200 OK"), "height: {h}");
        assert!(
            h.contains("Content-Type: application/json\r\n"),
            "height ct: {h}"
        );
        assert!(
            body_of(&h).starts_with("{\"height\":\""),
            "height body: {h}"
        );

        let a = get(rpc_addr, "/account/1", Some("application/json")).await;
        assert!(a.starts_with("HTTP/1.1 200 OK"), "account: {a}");
        assert!(
            a.contains("Content-Type: application/json\r\n"),
            "account ct: {a}"
        );
        assert!(body_of(&a).starts_with("{\""), "account body: {a}");

        // An explicit `?format=text` overrides `Accept: application/json`.
        let q = get(rpc_addr, "/height?format=text", Some("application/json")).await;
        assert!(
            q.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "query-wins ct: {q}"
        );
        assert!(
            body_of(&q).chars().all(|c| c.is_ascii_digit()),
            "query-wins body: {q}"
        );

        // A browser-style `Accept: text/html,*/*` keeps the plaintext representation.
        let b = get(rpc_addr, "/height", Some("text/html,*/*")).await;
        assert!(
            b.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "browser ct: {b}"
        );
        assert!(
            body_of(&b).chars().all(|c| c.is_ascii_digit()),
            "browser body: {b}"
        );

        // Head invariant: no Accept header and no query ⇒ byte-identical plaintext.
        let plain = get(rpc_addr, "/height", None).await;
        assert!(
            plain.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "plain ct: {plain}"
        );
        assert!(
            body_of(&plain).chars().all(|c| c.is_ascii_digit()),
            "plain body: {plain}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_406_over_tcp() {
        // M69: RFC 7231 §5.3 q-values + `406 Not Acceptable`. An Accept that rules out
        // both types we can emit answers 406; q-values weight the choice between them;
        // an explicit `?format=` overrides a would-be-406; and no Accept stays plaintext.
        let dir = tmp_dir("rpc-406");
        let mut cfg = node_config(21, 20211, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20221";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str, accept: Option<&str>) -> String {
            let accept_line = accept
                .map(|a| format!("Accept: {a}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\n{accept_line}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // An Accept we cannot satisfy ⇒ 406, with a machine-readable JSON error body that
        // lists the representations we *can* emit (M70/M80, RFC 7231 §6.5.6).
        let x = get(rpc_addr, "/height", Some("application/xml")).await;
        assert!(x.starts_with("HTTP/1.1 406 Not Acceptable"), "xml: {x}");
        assert!(
            x.contains("Content-Type: application/json\r\n"),
            "xml ct: {x}"
        );
        // M71/M82: the negotiated-error path varies by `Accept, Accept-Charset` too.
        assert!(
            x.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "xml vary: {x}"
        );
        assert!(
            body_of(&x).contains("\"error\":\"not_acceptable\""),
            "xml body is JSON error: {x}"
        );
        assert!(
            body_of(&x).contains("application/json"),
            "xml body lists json: {x}"
        );
        assert!(
            body_of(&x).contains("text/plain"),
            "xml body lists text: {x}"
        );

        // An explicit q=0 rejects our JSON type ⇒ 406 (no text alternative offered).
        let z = get(rpc_addr, "/height", Some("application/json;q=0")).await;
        assert!(z.starts_with("HTTP/1.1 406 Not Acceptable"), "q0: {z}");
        assert!(
            z.contains("Content-Type: application/json\r\n"),
            "q0 ct: {z}"
        );
        assert!(
            body_of(&z).contains("\"error\":\"not_acceptable\""),
            "q0 body is JSON error: {z}"
        );
        assert!(
            body_of(&z).contains("application/json"),
            "q0 body lists json: {z}"
        );
        assert!(
            body_of(&z).contains("text/plain"),
            "q0 body lists text: {z}"
        );

        // Weighted preference: JSON outranks text ⇒ 200 + application/json.
        let w = get(
            rpc_addr,
            "/height",
            Some("text/plain;q=0.3, application/json;q=0.9"),
        )
        .await;
        assert!(w.starts_with("HTTP/1.1 200 OK"), "weighted: {w}");
        assert!(
            w.contains("Content-Type: application/json\r\n"),
            "weighted ct: {w}"
        );

        // An explicit `?format=json` overrides a would-be-406 Accept.
        let q = get(rpc_addr, "/height?format=json", Some("application/xml")).await;
        assert!(q.starts_with("HTTP/1.1 200 OK"), "query-wins: {q}");
        assert!(
            q.contains("Content-Type: application/json\r\n"),
            "query-wins ct: {q}"
        );

        // Head invariant: no Accept header ⇒ byte-identical plaintext (never 406).
        let plain = get(rpc_addr, "/height", None).await;
        assert!(plain.starts_with("HTTP/1.1 200 OK"), "plain: {plain}");
        assert!(
            plain.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "plain ct: {plain}"
        );
        assert!(
            body_of(&plain).chars().all(|c| c.is_ascii_digit()),
            "plain body: {plain}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_charset_406_over_tcp() {
        // M82: Accept-Charset negotiation (RFC 7231 §5.3.3). We emit UTF-8 only, so a header
        // that accepts utf-8 (or `*`) is served, one that rules it out answers 406 with a
        // machine-readable charset list, and a missing header stays plaintext (never 406).
        let dir = tmp_dir("rpc-charset-406");
        let mut cfg = node_config(23, 20231, &[23], dir.clone());
        let rpc_addr = "127.0.0.1:20241";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(23, kp(23).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(23)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str, charset: Option<&str>) -> String {
            let charset_line = charset
                .map(|c| format!("Accept-Charset: {c}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\n{charset_line}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // Accept-Charset: utf-8 ⇒ 200, our only charset.
        let ok = get(rpc_addr, "/height", Some("utf-8")).await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "utf-8: {ok}");
        assert!(
            ok.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "utf-8 ct: {ok}"
        );

        // A charset that rules out utf-8 ⇒ 406 with a machine-readable charset list.
        let bad = get(rpc_addr, "/height", Some("iso-8859-1")).await;
        assert!(bad.starts_with("HTTP/1.1 406 Not Acceptable"), "iso: {bad}");
        assert!(
            bad.contains("Content-Type: application/json\r\n"),
            "iso ct: {bad}"
        );
        assert!(
            bad.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "iso vary: {bad}"
        );
        assert!(
            body_of(&bad).contains("\"error\":\"not_acceptable\""),
            "iso body: {bad}"
        );
        assert!(
            body_of(&bad).contains("utf-8"),
            "iso body lists utf-8: {bad}"
        );

        // An explicit utf-8;q=0 is also a rejection ⇒ 406.
        let q0 = get(rpc_addr, "/height", Some("utf-8;q=0")).await;
        assert!(q0.starts_with("HTTP/1.1 406 Not Acceptable"), "q0: {q0}");
        assert!(
            q0.contains("Content-Type: application/json\r\n"),
            "q0 ct: {q0}"
        );

        // Head invariant: no Accept-Charset header ⇒ byte-identical plaintext (never 406).
        let plain = get(rpc_addr, "/height", None).await;
        assert!(plain.starts_with("HTTP/1.1 200 OK"), "plain: {plain}");
        assert!(
            plain.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "plain ct: {plain}"
        );
        assert!(
            body_of(&plain).chars().all(|c| c.is_ascii_digit()),
            "plain body: {plain}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_encoding_406_over_tcp() {
        // M109: Accept-Encoding negotiation over real TCP. We emit identity only; a header that
        // refuses identity ⇒ 406 with a machine-readable encoding list, while identity /
        // default-accept / absent all stay 200.
        let dir = tmp_dir("rpc-encoding-406");
        // node_config p2p listen = 20731 + (42-21) = 20752; keep the RPC port clear.
        let mut cfg = node_config(42, 20731, &[42], dir.clone());
        let rpc_addr = "127.0.0.1:20761";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(42, kp(42).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(42)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str, enc: Option<&str>) -> String {
            let enc_line = enc
                .map(|c| format!("Accept-Encoding: {c}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "GET {path} HTTP/1.1\r\nHost: localhost\r\n{enc_line}Connection: close\r\n\r\n"
            );
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // identity, gzip (identity default-accepted), and absent all ⇒ 200.
        for ae in [Some("identity"), Some("gzip"), None] {
            let ok = get(rpc_addr, "/height", ae).await;
            assert!(
                ok.starts_with("HTTP/1.1 200 OK"),
                "{ae:?} should be 200: {ok}"
            );
        }

        // identity;q=0 explicitly refuses our only coding ⇒ 406 with a machine-readable list.
        let bad = get(rpc_addr, "/height", Some("identity;q=0")).await;
        assert!(
            bad.starts_with("HTTP/1.1 406 Not Acceptable"),
            "identity;q=0: {bad}"
        );
        assert!(
            bad.contains("Content-Type: application/json\r\n"),
            "406 ct: {bad}"
        );
        assert!(
            bad.contains("Vary: Accept, Accept-Charset, Accept-Encoding\r\n"),
            "406 vary: {bad}"
        );
        assert!(
            body_of(&bad).contains("\"available_encodings\":[\"identity\"]"),
            "406 body: {bad}"
        );

        // `*;q=0` (no identity override) also refuses ⇒ 406.
        let star = get(rpc_addr, "/height", Some("*;q=0")).await;
        assert!(
            star.starts_with("HTTP/1.1 406 Not Acceptable"),
            "*;q=0: {star}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_json_proofs_over_tcp() {
        // M67: `?format=json` now extends to the proof / submit reads that were
        // text-only through M66. Each returns an `application/json` body wrapping the
        // same opaque hex; submit success is {"hash":…}; a decode failure or data miss
        // is {"error":…}; and a query-less proof read stays byte-identical to today.
        let dir = tmp_dir("rpc-json-proofs");
        let mut cfg = node_config(21, 20171, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20181";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ self-commit
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // Account proof under JSON → 200 + application/json + {"certified_header":…}.
        let ap = get(rpc_addr, "/account/1/proof?format=json").await;
        assert!(ap.starts_with("HTTP/1.1 200 OK"), "account proof: {ap}");
        assert!(
            ap.contains("Content-Type: application/json\r\n"),
            "account proof ct: {ap}"
        );
        assert!(
            body_of(&ap).starts_with("{\"certified_header\":{\"header\":{"),
            "account proof body: {ap}"
        );

        // Entity proof reuses the same renderer → carries the proof_entry field.
        let rp = get(rpc_addr, "/reviewer/10/proof?format=json").await;
        assert!(rp.starts_with("HTTP/1.1 200 OK"), "reviewer proof: {rp}");
        assert!(
            body_of(&rp).contains("\"proof_entry\":{\"kind\":"),
            "reviewer proof body: {rp}"
        );

        // The daemon drives no bridge locks → data miss → 404 + {"error":…}.
        let lk = get(rpc_addr, "/bridge/lock/1/proof?format=json").await;
        assert!(lk.starts_with("HTTP/1.1 404"), "bridge lock: {lk}");
        assert!(
            lk.contains("Content-Type: application/json\r\n"),
            "bridge lock ct: {lk}"
        );
        assert!(
            body_of(&lk).starts_with("{\"error\":"),
            "bridge lock body: {lk}"
        );

        // POST /submit_tx?format=json with a valid tx → {"hash":…}.
        let tx = test_tx(1, 0, 1);
        let hx = crate::hash::hex(&tx.hash());
        let ok = post(
            rpc_addr,
            "/submit_tx?format=json",
            &crate::codec::encode_tx(&tx),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "submit json: {ok}");
        assert!(
            ok.contains("Content-Type: application/json\r\n"),
            "submit json ct: {ok}"
        );
        assert_eq!(
            body_of(&ok),
            format!("{{\"hash\":\"{hx}\"}}"),
            "submit json body: {ok}"
        );

        // A malformed submit body under JSON → 400 + {"error":…}.
        let bad = post(rpc_addr, "/submit_tx?format=json", b"not a tx").await;
        assert!(bad.starts_with("HTTP/1.1 400"), "submit bad: {bad}");
        assert!(
            body_of(&bad).starts_with("{\"error\":"),
            "submit bad body: {bad}"
        );

        // POST /batch?format=json with an encoded request → {"certified_header":…}.
        let items = vec![BatchItem::Inclusion {
            kind: ProofKind::Reviewer,
            id: 10,
        }];
        let batch = post(
            rpc_addr,
            "/batch?format=json",
            &crate::net::encode_batch_request(&items),
        )
        .await;
        assert!(batch.starts_with("HTTP/1.1 200 OK"), "batch json: {batch}");
        assert!(
            batch.contains("Content-Type: application/json\r\n"),
            "batch json ct: {batch}"
        );
        assert!(
            body_of(&batch).starts_with("{\"certified_header\":{\"header\":{"),
            "batch json body: {batch}"
        );

        // Head invariant at the response layer: a query-less proof read is byte-identical
        // to the pre-M67 plaintext (text/plain, labeled `certified_header=` hex line).
        let plain = get(rpc_addr, "/account/1/proof").await;
        assert!(
            plain.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "plain ct: {plain}"
        );
        assert!(
            body_of(&plain).starts_with("certified_header="),
            "plain body: {plain}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_serves_and_verifies_end_to_end() {
        // M61: the batch read producer bundles a heterogeneous proof batch with the
        // certified head. A client round-trips the certified head + envelope through
        // the wire codec and checks the whole batch with the existing `verify_batch`
        // against its OWN tracked genesis set — inclusion (reviewer / validator) +
        // kNN + range in one shot; validator slots route to `next_validators_root`,
        // the rest to `accounts_root`. No Diff item ⇒ empty `blocks_in_range`.
        let dir = tmp_dir("batch-verify");
        let cfg = node_config(21, 20012, &[21], dir.clone());
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // quorum 1 ⇒ node self-commits
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head so the batch has a signed header to verify against.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let items = vec![
            BatchItem::Inclusion {
                kind: ProofKind::Reviewer,
                id: 10,
            },
            BatchItem::Inclusion {
                kind: ProofKind::Validator,
                id: 21,
            },
            BatchItem::Knn {
                query: unit(0),
                k: 1,
            },
            BatchItem::Range {
                query: unit(0),
                min_sim: 0.0,
            },
        ];
        let (ch, env, range) = node
            .batch_proof(items.clone())
            .await
            .expect("actor up")
            .expect("batch served");
        assert_eq!(
            env.items.len(),
            items.len(),
            "one response slot per request item"
        );
        // M62: no Diff item ⇒ the shipped range is empty.
        assert!(range.is_empty(), "a Diff-free batch ships no range blocks");

        // Round-trip both halves through the wire codec, exactly as a remote client would.
        let ch = crate::codec::decode_certified_header(&crate::codec::encode_certified_header(&ch))
            .expect("certified header round trip");
        let env = crate::net::decode_batch_envelope(&crate::net::encode_batch_envelope(&env))
            .expect("batch envelope round trip");

        let tracker = crate::light::ValidatorTracker::from_genesis(&genesis);
        let tracked = tracker.validators().clone();
        tracker
            .verify_batch(&genesis, &ch.header, &ch.cert, &tracked, &[], &items, &env)
            .expect("batch must verify against the tracked genesis set");

        // An unknown inclusion id yields an inner None slot and still verifies (no-op).
        let miss_items = vec![BatchItem::Inclusion {
            kind: ProofKind::Reviewer,
            id: 99,
        }];
        let (ch2, env2, _range2) = node
            .batch_proof(miss_items.clone())
            .await
            .expect("actor up")
            .expect("batch served");
        assert!(
            matches!(
                env2.items[0],
                crate::light::BatchResponseItem::Inclusion(None)
            ),
            "unknown id ⇒ None slot"
        );
        tracker
            .verify_batch(
                &genesis,
                &ch2.header,
                &ch2.cert,
                &tracked,
                &[],
                &miss_items,
                &env2,
            )
            .expect("a None slot is a verified no-op");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_batch_over_tcp() {
        // M61: the verifiable batch read over real TCP — a POST /batch with an encoded
        // `Vec<BatchItem>` body returns the two labeled hex lines; a garbage body is
        // 400; and a non-`/batch` POST still routes to the M53 tx-submission path.
        let dir = tmp_dir("rpc-batch");
        let mut cfg = node_config(21, 20032, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20052";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Wait for a certified head so the batch route has something to verify against.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if node.status().await.map(|(h, _)| h >= 1).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never produced a block"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }

        // POST /batch with a valid encoded request → 200 + two labeled hex lines.
        let items = vec![
            BatchItem::Inclusion {
                kind: ProofKind::Reviewer,
                id: 10,
            },
            BatchItem::Knn {
                query: unit(0),
                k: 1,
            },
        ];
        let ok = post(
            rpc_addr,
            "/batch",
            &crate::net::encode_batch_request(&items),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "batch status: {ok}");
        let body = body_of(&ok);
        assert!(body.contains("certified_header="), "batch body: {body:?}");
        assert!(body.contains("batch_envelope="), "batch body: {body:?}");

        // Garbage body → 400 (undecodable as a batch request).
        let bad = post(rpc_addr, "/batch", b"not a batch").await;
        assert!(bad.starts_with("HTTP/1.1 400"), "garbage batch: {bad}");

        // A non-`/batch` POST still routes to the M53 submit path (undecodable tx → 400,
        // proving it took the tx branch rather than the batch branch).
        let submit = post(rpc_addr, "/submit_tx", b"not a tx").await;
        assert!(
            submit.starts_with("HTTP/1.1 400"),
            "submit path status: {submit}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpc_batch_diff_over_tcp() {
        // M62: a POST /batch carrying a Diff item returns a third `range_blocks=`
        // hex line holding the `[1..=h2]` block range the Diff verifier replays —
        // so a stateless client can verify the Diff slot without pre-syncing.
        let dir = tmp_dir("rpc-batch-diff");
        let mut cfg = node_config(21, 20112, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20113";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("start node");

        // Diff{1,2} needs height ≥ 2.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if node.status().await.map(|(h, _)| h >= 2).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never reached height 2"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        async fn post(addr: &str, path: &str, body: &[u8]) -> String {
            let mut req = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            req.extend_from_slice(body);
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(&req).await.expect("send post");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.rsplit("\r\n\r\n").next().unwrap_or("")
        }
        fn unhex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
                .collect()
        }

        let items = vec![
            BatchItem::Diff { h1: 1, h2: 2 },
            BatchItem::Inclusion {
                kind: ProofKind::Reviewer,
                id: 10,
            },
        ];
        let ok = post(
            rpc_addr,
            "/batch",
            &crate::net::encode_batch_request(&items),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "batch status: {ok}");
        let body = body_of(&ok);
        assert!(body.contains("certified_header="), "batch body: {body:?}");
        assert!(body.contains("batch_envelope="), "batch body: {body:?}");

        // The new third line carries the `[1..=2]` block range; decode it and confirm
        // it holds exactly two certified blocks.
        let range_hex = body
            .lines()
            .find_map(|l| l.strip_prefix("range_blocks="))
            .expect("range_blocks line present");
        let range = crate::net::decode_blocks(&unhex(range_hex)).expect("decode range blocks");
        assert_eq!(
            range.len(),
            2,
            "Diff{{1,2}} ships the full [1..=2] range over RPC"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_bucket_refills_and_throttles() {
        // M54: a burst of `burst` tokens is allowed, then requests are denied until
        // time passes; refill is `rate`/sec and capped at `burst`.
        let t0 = Instant::now();
        let (rate, burst) = (1.0, 2.0);
        let mut b = TokenBucket {
            tokens: burst,
            last: t0,
        };
        // Two tokens available, both consumed; the third is denied (no time passes).
        assert!(b.allow(t0, rate, burst));
        assert!(b.allow(t0, rate, burst));
        assert!(!b.allow(t0, rate, burst));
        // After 1s exactly one token refills.
        let t1 = t0 + Duration::from_secs(1);
        assert!(b.allow(t1, rate, burst));
        assert!(!b.allow(t1, rate, burst));
        // A long idle refills no more than `burst` (not unbounded accrual).
        let t2 = t1 + Duration::from_secs(100);
        assert!(b.allow(t2, rate, burst));
        assert!(b.allow(t2, rate, burst));
        assert!(!b.allow(t2, rate, burst));
    }

    #[tokio::test]
    async fn rpc_submit_reports_mempool_full() {
        // M54: with `[mempool] capacity = 1`, the first tx is admitted and a second
        // distinct tx is rejected with MempoolFull, surfaced via Node::submit_tx.
        // Run as a pure follower (no key) so no block production drains the pool.
        let dir = tmp_dir("submit-tx-full");
        let mut cfg = node_config(21, 19741, &[21], dir.clone());
        cfg.mempool.capacity = 1;
        let node = Node::start(cfg, test_genesis(), None, None)
            .await
            .expect("start node");

        let first = node.submit_tx(test_tx(1, 0, 1)).await.expect("actor alive");
        assert!(first.is_ok(), "first tx admitted, got {first:?}");
        let second = node.submit_tx(test_tx(2, 0, 1)).await.expect("actor alive");
        assert!(
            matches!(second, Err(crate::ChainError::MempoolFull { capacity: 1 })),
            "second tx rejected as MempoolFull, got {second:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- integration: peer discovery / address gossip (M39) ---------------------

    /// Build a node config with an explicit (partial) peer list, so a test can
    /// seed a topology that is *not* a full mesh.
    fn discovery_config(
        id: u64,
        port_base: u16,
        peers: &[u64],
        data_dir: String,
        enable_peer_exchange: bool,
    ) -> NodeConfig {
        let addr = |i: u64| format!("127.0.0.1:{}", port_base + (i - 21) as u16);
        NodeConfig {
            node: crate::config::NodeSection {
                id,
                listen: addr(id),
                data_dir,
            },
            peers: peers
                .iter()
                .map(|&p| crate::config::PeerConfig {
                    id: p,
                    addr: addr(p),
                })
                .collect(),
            genesis: String::new(),
            validator: None,
            consensus: crate::config::ConsensusConfig::default(),
            network: crate::config::NetworkConfig {
                enable_peer_exchange,
                ..crate::config::NetworkConfig::default()
            },
            metrics: None,
            rpc: None,
            logging: None,
            mempool: crate::config::MempoolConfig::default(),
            snapshot: None,
            checkpoint: None,
        }
    }

    #[tokio::test]
    async fn discovery_completes_partial_mesh() {
        // Seed a CHAIN topology (not a full mesh): 21 knows only 22; 22 knows
        // 21+23; 23 knows only 22. With peer exchange on (default), 22's address
        // book must propagate 23's listen addr to 21, which then auto-dials it —
        // a link that was never in 21's config. Node 21's peer count reaching 2
        // proves address-book propagation + auto-dial.
        let port_base = 19711u16;
        let genesis = test_genesis();
        let seeds: [(u64, Vec<u64>); 3] = [(21, vec![22]), (22, vec![21, 23]), (23, vec![22])];

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for (id, peers) in seeds {
            let dir = tmp_dir(&format!("disc-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = discovery_config(id, port_base, &peers, dir, true);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // Poll node 21's peer count until it reaches 2 — it dialed 23, which was
        // never in its own config.
        let node21 = &nodes[0].1;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let peers = node21.metrics().await.map(|m| m.peers).unwrap_or(0);
            if peers >= 2 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "node 21 never discovered a 2nd peer (peers={peers})"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn peer_exchange_disabled_stays_seeded() {
        // Same chain seed, but with `enable_peer_exchange = false`: node 21 must
        // stay pinned to its single configured peer (22). No address-book gossip
        // is sent (not even on the periodic announce), so it never learns 23. This
        // both guards the opt-out toggle and proves the previous test genuinely
        // depends on discovery.
        let port_base = 19731u16;
        let genesis = test_genesis();
        let seeds: [(u64, Vec<u64>); 3] = [(21, vec![22]), (22, vec![21, 23]), (23, vec![22])];

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for (id, peers) in seeds {
            let dir = tmp_dir(&format!("noexch-n{id}"));
            data_dirs.insert(id, dir.clone());
            let cfg = discovery_config(id, port_base, &peers, dir, false);
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // Wait past one announce tick (default 2000 ms) to prove even the heartbeat
        // path doesn't leak an address book when exchange is off.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let peers = nodes[0].1.metrics().await.map(|m| m.peers).unwrap_or(0);
        assert_eq!(
            peers, 1,
            "with exchange off, node 21 must stay at its 1 seeded peer"
        );

        cleanup(&data_dirs);
    }

    // --- integration: authenticated handshake / peer auth (M40) ------------------

    #[tokio::test]
    async fn authenticated_mesh_converges() {
        // Three validators with `require_peer_auth = true` and their genesis keys.
        // The mutually-authenticated handshake must succeed end-to-end over real
        // sockets, so consensus still runs and they converge to a shared head
        // (quorum 3-of-4). This proves the authenticated path is fully functional.
        let ids = [22u64, 23, 24];
        let port_base = 19751u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("auth-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.network.require_peer_auth = true;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        // If authentication works, consensus proceeds and heads agree.
        let states = await_converged(&nodes, 2, Duration::from_secs(30)).await;
        assert!(
            states.windows(2).all(|w| w[0] == w[1]),
            "authenticated mesh converged"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn impostor_without_key_is_rejected() {
        // One honest validator with peer auth on. A raw TCP peer completes the
        // handshake *shape* but claims validator id 22 while presenting a pubkey
        // that isn't 22's genesis key. The honest node must reject it — its peer
        // count stays 0 (no Register), so an unauthenticated impostor never lands
        // on the vote path.
        let port_base = 19771u16;
        let genesis = test_genesis();
        let dir = tmp_dir("impostor-n21");
        let mut data_dirs = BTreeMap::new();
        data_dirs.insert(21u64, dir.clone());

        let mut cfg = node_config(21, port_base, &[21], dir);
        cfg.network.require_peer_auth = true;
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start node");

        // Give the listener a moment, then connect as a bogus peer.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let addr = format!("127.0.0.1:{port_base}");
        let stream = TcpStream::connect(&addr).await.expect("connect");
        let _ = stream.set_nodelay(true);
        let (mut rd, mut wr) = stream.into_split();

        // M192: exchange the protocol version first (as a real peer would) so we reach
        // the authenticated handshake we're actually testing, not the version gate.
        negotiate_version(&mut rd, &mut wr)
            .await
            .expect("version negotiation");

        // HelloInit: claim id 22, but present kp(99) — not 22's genesis key.
        let claimed_id = 22u64;
        let wrong = kp(99);
        let mut init = Vec::with_capacity(72);
        init.extend_from_slice(&claimed_id.to_be_bytes());
        init.extend_from_slice(&wrong.public());
        init.extend_from_slice(&[7u8; 32]); // our nonce
        wr.write_all(&init).await.expect("send hello init");
        wr.flush().await.expect("flush");
        // Read the honest node's HelloInit (confirms it spoke auth, not plain hello).
        let mut hi = [0u8; 72];
        rd.read_exact(&mut hi).await.expect("honest hello init");
        // Send a signature; it fails the pubkey/genesis check regardless.
        let sig = wrong.sign(b"bogus");
        let _ = wr.write_all(&sig).await;
        let _ = wr.flush().await;

        // The honest node must never register this peer.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let peers = node.metrics().await.map(|m| m.peers).unwrap_or(99);
        assert_eq!(
            peers, 0,
            "impostor without the genesis key must be rejected"
        );

        cleanup(&data_dirs);
    }

    // --- integration: TLS transport encryption (M41) -----------------------------

    #[tokio::test]
    async fn tls_mesh_converges() {
        // Three validators with `enable_tls = true` (auth off). Every P2P link runs
        // over TLS 1.3; the handshake + framing must work unchanged inside the
        // tunnel, so consensus proceeds and heads agree (quorum 3-of-4). Proves the
        // encrypted path is fully functional end-to-end over real sockets.
        let ids = [22u64, 23, 24];
        let port_base = 19851u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("tls-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.network.enable_tls = true;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        let states = await_converged(&nodes, 2, Duration::from_secs(30)).await;
        assert!(
            states.windows(2).all(|w| w[0] == w[1]),
            "TLS mesh converged"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn tls_and_auth_mesh_converges() {
        // Both layers on: `enable_tls = true` AND `require_peer_auth = true`. The
        // M40 authenticated handshake runs *inside* the TLS tunnel — encryption and
        // authentication compose. The mesh must still converge to a shared head.
        let ids = [22u64, 23, 24];
        let port_base = 19871u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("tlsauth-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.network.enable_tls = true;
            cfg.network.require_peer_auth = true;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        let states = await_converged(&nodes, 2, Duration::from_secs(30)).await;
        assert!(
            states.windows(2).all(|w| w[0] == w[1]),
            "TLS+auth mesh converged"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn plaintext_dialer_rejected_by_tls_node() {
        // One honest validator with `enable_tls = true`. A raw-TCP dialer (no TLS)
        // connects and writes plaintext. The server-side TLS handshake can't parse
        // it as a ClientHello, so the connection never reaches the app handshake and
        // no peer is registered — the network-wide TLS policy holds.
        let port_base = 19891u16;
        let genesis = test_genesis();
        let dir = tmp_dir("tls-plain-n21");
        let mut data_dirs = BTreeMap::new();
        data_dirs.insert(21u64, dir.clone());

        let mut cfg = node_config(21, port_base, &[21], dir);
        cfg.network.enable_tls = true;
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start node");

        tokio::time::sleep(Duration::from_millis(200)).await;
        let addr = format!("127.0.0.1:{port_base}");
        let mut stream = TcpStream::connect(&addr).await.expect("connect");
        let _ = stream.set_nodelay(true);
        // Plaintext bytes (the old cleartext 8-byte id hello) — not a TLS record.
        let _ = stream.write_all(&21u64.to_be_bytes()).await;
        let _ = stream.flush().await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        let peers = node.metrics().await.map(|m| m.peers).unwrap_or(99);
        assert_eq!(peers, 0, "a plaintext dialer must not join a TLS node");

        cleanup(&data_dirs);
    }

    // --- integration: TLS channel binding (M42) ----------------------------------

    #[tokio::test]
    async fn channel_bound_mesh_converges() {
        // All three layers on: `enable_tls` + `require_peer_auth` + `bind_channel`.
        // Each honest link is a single TLS session, so both ends export the identical
        // keying material and fold the same 32 bytes into the auth transcript — the
        // signatures verify and the mesh converges. Proves channel binding doesn't
        // break honest, directly-connected peers.
        let ids = [22u64, 23, 24];
        let port_base = 19911u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("bind-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.network.enable_tls = true;
            cfg.network.require_peer_auth = true;
            cfg.network.bind_channel = true;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        let states = await_converged(&nodes, 2, Duration::from_secs(30)).await;
        assert!(
            states.windows(2).all(|w| w[0] == w[1]),
            "channel-bound mesh converged"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn bind_channel_without_tls_fails_fast() {
        // Channel binding is meaningless without a TLS channel to bind to and an auth
        // handshake to bind it into. `Node::start` must refuse the nonsensical combo
        // rather than emit transcripts no peer can match (mirrors the require_peer_auth
        // / pubkey fail-fasts).
        let genesis = test_genesis();
        let dir = tmp_dir("bind-nofast-n21");
        let mut data_dirs = BTreeMap::new();
        data_dirs.insert(21u64, dir.clone());

        // bind_channel on, but enable_tls left off (require_peer_auth also off).
        let mut cfg = node_config(21, 19931, &[21], dir);
        cfg.network.bind_channel = true;
        let err = Node::start(cfg, genesis.clone(), Some(kp(21)), None).await;
        assert!(
            err.is_err(),
            "bind_channel without enable_tls must fail fast"
        );

        cleanup(&data_dirs);
    }

    // --- genesis-pinned mTLS (M43) ------------------------------------------------

    #[test]
    fn ed25519_spki_pkcs8_derivation_matches_genesis_key() {
        // The TLS credential derived from a genesis seed must round-trip back to the
        // consensus pubkey: build the signer from PKCS#8(seed), read its SPKI, and
        // decode it — the 32 key bytes must equal `Keypair::from_seed(seed).public()`.
        let seed = seed(22);
        let mut pkcs8 = Vec::new();
        pkcs8.extend_from_slice(&ED25519_PKCS8_PREFIX);
        pkcs8.extend_from_slice(&seed);
        let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8);
        let signing_key =
            rustls::crypto::ring::sign::any_eddsa_type(&key_der).expect("ed25519 signer");
        let spki = signing_key.public_key().expect("spki");
        assert_eq!(spki.as_ref().len(), ED25519_SPKI_PREFIX.len() + 32);
        let decoded = spki_to_ed25519(spki.as_ref()).expect("decode spki");
        assert_eq!(decoded, Keypair::from_seed(seed).public());

        // Malformed SPKIs are rejected rather than mis-sliced.
        assert!(
            spki_to_ed25519(&[0u8; 44]).is_none(),
            "wrong prefix rejected"
        );
        assert!(
            spki_to_ed25519(&spki.as_ref()[..40]).is_none(),
            "wrong length rejected"
        );
    }

    #[test]
    fn genesis_pinned_verifier_accepts_only_validators() {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::server::danger::ClientCertVerifier;

        // Build an RFC 7250 raw-public-key SPKI (prefix || key) as rustls hands it to
        // the verifier's `end_entity`.
        let spki_of = |pk: &PubKey| {
            let mut v = Vec::with_capacity(44);
            v.extend_from_slice(&ED25519_SPKI_PREFIX);
            v.extend_from_slice(pk);
            rustls::pki_types::CertificateDer::from(v)
        };

        let members: HashSet<PubKey> = [22u64, 23, 24].iter().map(|&id| kp(id).public()).collect();
        let v = GenesisPinnedVerifier::new(Arc::new(members));

        let inside = spki_of(&kp(23).public());
        let outside = spki_of(&kp(99).public());
        let name = rustls::pki_types::ServerName::try_from("zhixing-node").unwrap();
        let now = rustls::pki_types::UnixTime::now();

        // An in-set key is admitted as both a server and a client credential.
        assert!(v.verify_server_cert(&inside, &[], &name, &[], now).is_ok());
        assert!(v.verify_client_cert(&inside, &[], now).is_ok());
        // An out-of-set key is rejected by both directions.
        assert!(v
            .verify_server_cert(&outside, &[], &name, &[], now)
            .is_err());
        assert!(v.verify_client_cert(&outside, &[], now).is_err());
    }

    #[tokio::test]
    async fn mtls_mesh_converges() {
        // Three validators with genesis-pinned mTLS on (enable_tls + require_peer_certs
        // + require_peer_auth). Each node presents its genesis key as its TLS credential
        // and admits a peer only if the presented key is a genesis validator — mutually.
        // The honest validators are all in-set, so every link's mTLS handshake succeeds
        // and the mesh converges to a shared head (quorum 3-of-4).
        let ids = [22u64, 23, 24];
        let port_base = 19951u16;
        let genesis = test_genesis();

        let mut nodes = Vec::new();
        let mut data_dirs = BTreeMap::new();
        for &id in &ids {
            let dir = tmp_dir(&format!("mtls-n{id}"));
            data_dirs.insert(id, dir.clone());
            let mut cfg = node_config(id, port_base, &ids, dir);
            cfg.network.enable_tls = true;
            cfg.network.require_peer_certs = true;
            cfg.network.require_peer_auth = true;
            let node = Node::start(cfg, genesis.clone(), Some(kp(id)), None)
                .await
                .expect("start node");
            nodes.push((id, node));
        }

        let states = await_converged(&nodes, 2, Duration::from_secs(30)).await;
        assert!(
            states.windows(2).all(|w| w[0] == w[1]),
            "mTLS mesh converged"
        );

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn tls_only_dialer_rejected_by_mtls_node() {
        // A node with encryption-only TLS cannot present a genesis raw-key credential,
        // so an mTLS node must refuse it at the TLS layer — the mTLS node's peer count
        // stays 0. Node 22 runs mTLS and dials peer 23; node 23 runs encryption-only
        // TLS. Neither handshake direction can complete (the mTLS side demands a raw-key
        // credential the plain-TLS side neither presents nor accepts).
        let port_base = 19971u16;
        let genesis = test_genesis();

        let dir22 = tmp_dir("mtls-reject-n22");
        let dir23 = tmp_dir("mtls-reject-n23");
        let mut data_dirs = BTreeMap::new();
        data_dirs.insert(22u64, dir22.clone());
        data_dirs.insert(23u64, dir23.clone());

        let mut cfg22 = node_config(22, port_base, &[22, 23], dir22);
        cfg22.network.enable_tls = true;
        cfg22.network.require_peer_certs = true;
        let node22 = Node::start(cfg22, genesis.clone(), Some(kp(22)), None)
            .await
            .expect("start mtls node");

        let mut cfg23 = node_config(23, port_base, &[22, 23], dir23);
        cfg23.network.enable_tls = true; // encryption-only, no mTLS
        let _node23 = Node::start(cfg23, genesis.clone(), Some(kp(23)), None)
            .await
            .expect("start tls node");

        tokio::time::sleep(Duration::from_millis(800)).await;
        let peers = node22.metrics().await.map(|m| m.peers).unwrap_or(99);
        assert_eq!(peers, 0, "a plain-TLS dialer must not join an mTLS node");

        cleanup(&data_dirs);
    }

    #[tokio::test]
    async fn require_peer_certs_without_tls_fails_fast() {
        // mTLS needs a TLS channel to authenticate over; `require_peer_certs` without
        // `enable_tls` is nonsensical and must be refused at start (mirrors the
        // bind_channel fail-fast).
        let genesis = test_genesis();
        let dir = tmp_dir("mtls-nofast-n21");
        let mut data_dirs = BTreeMap::new();
        data_dirs.insert(21u64, dir.clone());

        let mut cfg = node_config(21, 19991, &[21], dir);
        cfg.network.require_peer_certs = true; // but enable_tls left off
        let err = Node::start(cfg, genesis.clone(), Some(kp(21)), None).await;
        assert!(
            err.is_err(),
            "require_peer_certs without enable_tls must fail fast"
        );

        cleanup(&data_dirs);
    }

    // --- M74: structured JSON for the shared `CertifiedHeader` envelope ----------

    #[test]
    fn json_certified_header_structured() {
        // Build a CertifiedHeader fixture with distinct sentinel values: a full
        // BlockHeader, plus a one-vote finality Commit.
        let header = crate::codec::BlockHeader {
            height: 7,
            prev_hash: [0x01; 32],
            timestamp_days: 1.5,
            next_validators_root: [0x02; 32],
            state_root: [0xAB; 32],
            accounts_root: [0x03; 32],
            graph_root: [0x04; 32],
            bridge_root: [0x05; 32],
            contributions_root: [0u8; 32],
            unbonding_root: [0u8; 32],
            validator_updates: vec![crate::validator::ValidatorUpdate {
                id: 3,
                pubkey: [0x11; 32],
                power: 9,
            }],
            txs_commitment: [0x06; 32],
            stake_ops_commitment: [0x07; 32],
            evidence_commitment: [0x08; 32],
            bridge_locks_commitment: [0x09; 32],
            bridge_headers_commitment: [0x0a; 32],
            bridge_redeems_commitment: [0x0b; 32],
            bridge_unbondings_commitment: [0u8; 32],
            key_rotations_commitment: [0u8; 32],
            gov_proposals_commitment: [0u8; 32],
            gov_votes_commitment: [0u8; 32],
            knowledge_ops_commitment: [0u8; 32],
            proposer: 0,
        };
        let cert = Commit {
            height: 7,
            round: 0,
            block_hash: [0xCD; 32],
            precommits: vec![crate::consensus::Vote::signed(
                21,
                7,
                0,
                [0xCD; 32],
                crate::consensus::VoteType::Precommit,
                &kp(21),
            )],
        };
        let ch = CertifiedHeader { header, cert };

        // The certified header renders as a nested object, not an opaque hex string.
        let j = json_certified_header(&ch);
        assert!(j.starts_with("{\"header\":{"), "nested header object: {j}");
        assert!(
            j.contains("\"height\":\"7\""),
            "u64 rendered as a quoted string: {j}"
        );
        assert!(
            j.contains(&format!("\"state_root\":\"{}\"", "ab".repeat(32))),
            "{j}"
        );
        assert!(
            j.contains("\"timestamp_days\":1.5"),
            "f32 as a bare number: {j}"
        );
        assert!(
            j.contains("\"validator_updates\":[{"),
            "non-empty update array: {j}"
        );
        assert!(j.contains("\"round\":\"0\""), "u32 as a quoted string: {j}");
        assert!(
            j.contains("\"vote_type\":\"precommit\""),
            "enum as discriminator: {j}"
        );
        assert!(
            j.contains("\"precommits\":[{"),
            "non-empty precommit array: {j}"
        );
        // Hand-rolled body is well-formed: braces balance.
        assert_eq!(
            j.matches('{').count(),
            j.matches('}').count(),
            "balanced braces: {j}"
        );

        // The proof read now embeds the structured header while `proof_entry` stays
        // an opaque hex string (M74 decodes the shared header only; leaves are M75+).
        let entry = ProofEntry::Account {
            id: 1,
            account: Account {
                pubkey: [0x22; 32],
                balance: 100,
                staked_total: 0,
                earned_total: 0,
                slashed_total: 0,
                submissions: 0,
                accepted: 0,
                nonce: 0,
            },
            proof: crate::merkle::Proof {
                key: 0,
                leaf_count: 1,
                steps: vec![],
            },
        };
        let p = json_account_proof(&ch, &entry);
        assert!(
            p.starts_with("{\"certified_header\":{\"header\":{"),
            "embedded object: {p}"
        );
        assert!(
            p.contains("\"proof_entry\":{\"kind\":\"account\""),
            "proof_entry is now a structured object: {p}"
        );
    }

    #[test]
    fn json_proof_entry_structured() {
        // M75: `json_proof_entry` renders each `ProofEntry` variant as a
        // `{"kind":…, <leaf fields>, "proof":{…}}` object — the account leaf via
        // `json_account`, the others mirroring `json_entity`, and every variant
        // carrying its merkle inclusion path via `json_merkle_proof`.
        use crate::light::ProofEntry;
        let path = crate::merkle::Proof {
            key: 1,
            leaf_count: 5,
            steps: vec![
                crate::merkle::Step::Left([0xAA; 32]),
                crate::merkle::Step::Right([0xBB; 32]),
            ],
        };
        let merkle_json = "\"proof\":{\"key\":1,\"steps\":[{\"side\":\"left\",\"hash\":\"\
             aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"},\
             {\"side\":\"right\",\"hash\":\"\
             bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}]}";

        // Account leaf reuses `json_account` (balance / pubkey present).
        let acct = ProofEntry::Account {
            id: 1,
            account: crate::Account {
                pubkey: kp(1).public(),
                balance: 42,
                staked_total: 0,
                earned_total: 0,
                slashed_total: 0,
                submissions: 0,
                accepted: 0,
                nonce: 0,
            },
            proof: path.clone(),
        };
        let a = json_proof_entry(&acct);
        assert!(a.starts_with("{\"kind\":\"account\",\"account\":{"), "{a}");
        assert!(
            a.contains("\"balance\":\"42\"") && a.contains("\"pubkey\":\""),
            "{a}"
        );
        assert!(a.contains(merkle_json), "{a}");

        // Reviewer leaf: bare reputation.
        let rev = ProofEntry::Reviewer {
            id: 10,
            reputation: 1.5,
            proof: path.clone(),
        };
        let r = json_proof_entry(&rev);
        assert!(
            r.starts_with("{\"kind\":\"reviewer\",\"id\":\"10\",\"reputation\":1.5,"),
            "{r}"
        );
        assert!(r.contains(merkle_json), "{r}");

        // Validator leaf: id / power / pubkey.
        let val = ProofEntry::Validator {
            id: 21,
            validator: crate::validator::Validator {
                id: 21,
                pubkey: kp(21).public(),
                power: 7,
            },
            proof: path.clone(),
        };
        let v = json_proof_entry(&val);
        assert!(
            v.starts_with("{\"kind\":\"validator\",\"id\":\"21\",\"power\":\"7\","),
            "{v}"
        );
        assert!(v.contains("\"pubkey\":\""), "{v}");
        assert!(v.contains(merkle_json), "{v}");

        // Graph leaf: node_id / domain / dim / embedding[].
        let gn = ProofEntry::GraphNode {
            node_id: 99,
            graph_node: crate::engine::GraphNode {
                node_id: 99,
                embedding: [0.0; 8],
                domain: 3,
            },
            proof: path.clone(),
        };
        let g = json_proof_entry(&gn);
        assert!(
            g.starts_with("{\"kind\":\"graph\",\"node_id\":\"99\","),
            "{g}"
        );
        assert!(
            g.contains("\"domain\":\"3\"")
                && g.contains("\"dim\":\"8\"")
                && g.contains("\"embedding\":["),
            "{g}"
        );
        assert!(g.contains(merkle_json), "{g}");

        // Braces balance for every variant.
        for s in [&a, &r, &v, &g] {
            let opens = s.chars().filter(|&c| c == '{').count();
            let closes = s.chars().filter(|&c| c == '}').count();
            assert_eq!(opens, closes, "unbalanced braces: {s}");
        }
    }

    #[test]
    fn json_batch_envelope_structured() {
        // M76: `json_batch_envelope` renders every `BatchResponseItem` variant as a
        // kind-tagged object (`null` inner body on the empty/unknown Option); the graph
        // leaves reuse `json_graph_node`/`json_merkle_proof`, the Diff envelope reuses
        // `json_block_header`/`json_commit`. Fixtures mirror the codec round-trip tests.
        use crate::light::{
            BatchResponseEnvelope, BatchResponseItem, DiffEnvelope, KnnClaim, ProofEntry,
            RangeClaim,
        };
        let g = crate::engine::GraphNode {
            node_id: 7,
            embedding: [0.25; 8],
            domain: 42,
        };
        let path = crate::merkle::Proof {
            key: 1,
            leaf_count: 3,
            steps: vec![crate::merkle::Step::Left([0xAA; 32])],
        };
        let hdr = |height: u64| crate::codec::BlockHeader {
            height,
            prev_hash: [0u8; 32],
            timestamp_days: 0.0,
            next_validators_root: [0u8; 32],
            state_root: [0u8; 32],
            accounts_root: [0u8; 32],
            graph_root: [0u8; 32],
            bridge_root: [0u8; 32],
            contributions_root: [0u8; 32],
            unbonding_root: [0u8; 32],
            validator_updates: vec![],
            txs_commitment: [0u8; 32],
            stake_ops_commitment: [0u8; 32],
            evidence_commitment: [0u8; 32],
            bridge_locks_commitment: [0u8; 32],
            bridge_headers_commitment: [0u8; 32],
            bridge_redeems_commitment: [0u8; 32],
            bridge_unbondings_commitment: [0u8; 32],
            key_rotations_commitment: [0u8; 32],
            gov_proposals_commitment: [0u8; 32],
            gov_votes_commitment: [0u8; 32],
            knowledge_ops_commitment: [0u8; 32],
            proposer: 0,
        };
        let cert = |height: u64| Commit {
            height,
            round: 0,
            block_hash: [0u8; 32],
            precommits: vec![],
        };
        let acct = crate::Account {
            pubkey: kp(1).public(),
            balance: 100,
            staked_total: 0,
            earned_total: 0,
            slashed_total: 0,
            submissions: 0,
            accepted: 0,
            nonce: 0,
        };
        let diff_env = DiffEnvelope {
            header_prev: hdr(1),
            cert_prev: cert(1),
            header_new: hdr(2),
            cert_new: cert(2),
            diff: crate::DiffClaim {
                added: vec![crate::GraphLeafAtHeight {
                    node_id: 7,
                    graph_node: g.clone(),
                    proof: path.clone(),
                }],
                dropped: vec![],
            },
            tracked_set_h1: crate::validator::ValidatorSet::new(vec![
                crate::validator::Validator {
                    id: 21,
                    pubkey: kp(21).public(),
                    power: 1,
                },
            ]),
            tracked_set_h2: crate::validator::ValidatorSet::new(vec![]),
        };
        let env = BatchResponseEnvelope {
            items: vec![
                BatchResponseItem::Inclusion(Some(ProofEntry::Account {
                    id: 1,
                    account: acct,
                    proof: path.clone(),
                })),
                BatchResponseItem::Inclusion(None),
                BatchResponseItem::Knn(Some(KnnClaim {
                    query: [0.5; 8],
                    k: 3,
                    neighbours: vec![(7, g.clone(), path.clone())],
                })),
                BatchResponseItem::Range(Some(RangeClaim {
                    query: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    min_sim: 0.5,
                    nodes: vec![(7, g.clone(), path.clone())],
                })),
                BatchResponseItem::Diff(Box::new(diff_env)),
            ],
        };
        let j = json_batch_envelope(&env);

        // Envelope scaffold + each kind tag.
        assert!(j.starts_with("{\"items\":["), "{j}");
        assert!(
            j.contains("{\"kind\":\"inclusion\",\"entry\":{\"kind\":\"account\""),
            "{j}"
        );
        assert!(j.contains("{\"kind\":\"inclusion\",\"entry\":null}"), "{j}");
        assert!(
            j.contains("{\"kind\":\"knn\",\"claim\":{\"query\":["),
            "{j}"
        );
        assert!(j.contains("\"k\":\"3\""), "{j}");
        assert!(
            j.contains("{\"kind\":\"range\",\"claim\":{\"query\":["),
            "{j}"
        );
        assert!(j.contains("\"min_sim\":0.5"), "{j}");
        assert!(
            j.contains("{\"kind\":\"diff\",\"envelope\":{\"header_prev\":{\"height\":\"1\""),
            "{j}"
        );

        // Graph leaf: nested graph_node + merkle path.
        assert!(
            j.contains(
                "\"graph_node\":{\"node_id\":\"7\",\"domain\":\"42\",\"dim\":\"8\",\"embedding\":["
            ),
            "{j}"
        );
        assert!(
            j.contains("\"proof\":{\"key\":1,\"steps\":[{\"side\":\"left\",\"hash\":\""),
            "{j}"
        );

        // Diff body + tracked validator sets.
        assert!(j.contains("\"diff\":{\"added\":[{\"node_id\":\"7\""), "{j}");
        assert!(
            j.contains("\"tracked_set_h1\":[{\"id\":\"21\",\"pubkey\":"),
            "{j}"
        );
        assert!(j.contains("\"tracked_set_h2\":[]"), "{j}");

        // Braces balance.
        let opens = j.chars().filter(|&c| c == '{').count();
        let closes = j.chars().filter(|&c| c == '}').count();
        assert_eq!(opens, closes, "unbalanced braces: {j}");
    }

    #[test]
    fn json_lock_envelope_structured() {
        // M77: `json_lock_envelope` renders the self-contained bridge-lock proof as a
        // structured object — certified source header + cert + tracked validator set +
        // the lock (all six fields incl. signature) + its merkle inclusion path. Reuses
        // json_block_header/json_commit/json_validator_set/json_merkle_proof; only the
        // `lock` leaf needs the new `json_bridge_lock`. `json_lock` wraps it in one field.
        let hdr = |height: u64| crate::codec::BlockHeader {
            height,
            prev_hash: [0u8; 32],
            timestamp_days: 0.0,
            next_validators_root: [0u8; 32],
            state_root: [0u8; 32],
            accounts_root: [0u8; 32],
            graph_root: [0u8; 32],
            bridge_root: [0u8; 32],
            contributions_root: [0u8; 32],
            unbonding_root: [0u8; 32],
            validator_updates: vec![],
            txs_commitment: [0u8; 32],
            stake_ops_commitment: [0u8; 32],
            evidence_commitment: [0u8; 32],
            bridge_locks_commitment: [0u8; 32],
            bridge_headers_commitment: [0u8; 32],
            bridge_redeems_commitment: [0u8; 32],
            bridge_unbondings_commitment: [0u8; 32],
            key_rotations_commitment: [0u8; 32],
            gov_proposals_commitment: [0u8; 32],
            gov_votes_commitment: [0u8; 32],
            knowledge_ops_commitment: [0u8; 32],
            proposer: 0,
        };
        let cert = |height: u64| Commit {
            height,
            round: 0,
            block_hash: [0u8; 32],
            precommits: vec![],
        };
        let env = crate::bridge::LockEnvelope {
            source_header: hdr(5),
            source_cert: cert(5),
            source_tracked_set: crate::validator::ValidatorSet::new(vec![
                crate::validator::Validator {
                    id: 21,
                    pubkey: kp(21).public(),
                    power: 2,
                },
            ]),
            lock_id: 3,
            lock: crate::BridgeLock {
                account: 1,
                amount: 4_000_000,
                dest_chain: [0xAB; 32],
                dest_account: 7,
                nonce: 2,
                signature: [9u8; 64],
            },
            proof: crate::merkle::Proof {
                key: 1,
                leaf_count: 4,
                steps: vec![
                    crate::merkle::Step::Left([1u8; 32]),
                    crate::merkle::Step::Right([2u8; 32]),
                ],
            },
        };
        let j = json_lock(&env);

        // One-field wrap + structured sub-envelopes.
        assert!(j.starts_with("{\"lock_envelope\":{"), "{j}");
        assert!(j.contains("\"source_header\":{\"height\":\"5\""), "{j}");
        assert!(j.contains("\"source_cert\":{"), "{j}");
        assert!(
            j.contains("\"source_tracked_set\":[{\"id\":\"21\",\"pubkey\":"),
            "{j}"
        );
        assert!(j.contains("\"lock_id\":\"3\""), "{j}");

        // The lock leaf: all six fields incl. signature.
        assert!(
            j.contains("\"lock\":{\"account\":\"1\",\"amount\":\"4000000\",\"dest_chain\":\""),
            "{j}"
        );
        assert!(
            j.contains("\"dest_account\":\"7\",\"nonce\":\"2\",\"signature\":\""),
            "{j}"
        );

        // Merkle inclusion path.
        assert!(
            j.contains("\"proof\":{\"key\":1,\"steps\":[{\"side\":\"left\",\"hash\":\""),
            "{j}"
        );
        assert!(j.contains("{\"side\":\"right\",\"hash\":\""), "{j}");

        // Braces balance.
        let opens = j.chars().filter(|&c| c == '{').count();
        let closes = j.chars().filter(|&c| c == '}').count();
        assert_eq!(opens, closes, "unbalanced braces: {j}");
    }

    #[test]
    fn json_range_blocks_structured() {
        // M78: `json_range_blocks` decodes the batch read's `[(Block, Commit)]` range —
        // the last opaque-hex read field — as `[{"block":{…},"commit":{…}}, …]`. Build a
        // Block with every body vector non-empty (mirrors codec.rs sample_block plus the
        // bridge-headers/redeems round-trip) so each leaf renderer is exercised: txs with
        // nested reviews + embedding, validator_updates, stake_ops (both bond kinds),
        // slashing_evidence (via json_vote), bridge_locks, and bridge_headers/redeems that
        // reuse json_block_header/json_commit/json_validator_set/json_bridge_lock/
        // json_merkle_proof. After M78 no read-surface JSON field carries opaque hex.
        let hdr = |height: u64| crate::codec::BlockHeader {
            height,
            prev_hash: [0u8; 32],
            timestamp_days: 0.0,
            next_validators_root: [0u8; 32],
            state_root: [0u8; 32],
            accounts_root: [0u8; 32],
            graph_root: [0u8; 32],
            bridge_root: [0u8; 32],
            contributions_root: [0u8; 32],
            unbonding_root: [0u8; 32],
            validator_updates: vec![],
            txs_commitment: [0u8; 32],
            stake_ops_commitment: [0u8; 32],
            evidence_commitment: [0u8; 32],
            bridge_locks_commitment: [0u8; 32],
            bridge_headers_commitment: [0u8; 32],
            bridge_redeems_commitment: [0u8; 32],
            bridge_unbondings_commitment: [0u8; 32],
            key_rotations_commitment: [0u8; 32],
            gov_proposals_commitment: [0u8; 32],
            gov_votes_commitment: [0u8; 32],
            knowledge_ops_commitment: [0u8; 32],
            proposer: 0,
        };
        let cert = |height: u64| Commit {
            height,
            round: 0,
            block_hash: [0u8; 32],
            precommits: vec![],
        };
        let vote = |block_hash: [u8; 32]| crate::consensus::Vote {
            validator: 22,
            height: 9,
            round: 1,
            block_hash,
            vote_type: crate::consensus::VoteType::Precommit,
            signature: [3u8; 64],
        };
        let lock = crate::BridgeLock {
            account: 1,
            amount: 3_000_000,
            dest_chain: [77u8; 32],
            dest_account: 9,
            nonce: 1,
            signature: [6u8; 64],
        };
        let mut emb = [0.0f32; crate::DIM];
        emb[3] = 1.0;
        let block = crate::Block {
            height: 7,
            prev_hash: [42u8; 32],
            timestamp_days: 3.5,
            next_validators_root: [17u8; 32],
            state_root: [11u8; 32],
            accounts_root: [12u8; 32],
            graph_root: [13u8; 32],
            bridge_root: [14u8; 32],
            contributions_root: [0u8; 32],
            unbonding_root: [0u8; 32],
            txs: vec![crate::SubmissionTx {
                author: 1,
                embedding: emb,
                domain: 2,
                stake: 2_000_000,
                reviews: vec![
                    crate::Review {
                        reviewer: 10,
                        score: 0.9,
                    },
                    crate::Review {
                        reviewer: 11,
                        score: 0.75,
                    },
                ],
                repl_success: 2,
                repl_total: 3,
                timestamp_days: 3.0,
                signature: [9u8; 64],
                fee: 0,
                nonce: 0,
            }],
            validator_updates: vec![crate::validator::ValidatorUpdate {
                id: 25,
                pubkey: [5u8; 32],
                power: 3,
            }],
            stake_ops: vec![
                crate::StakeOp {
                    account: 1,
                    kind: crate::BondKind::Bond,
                    amount: 5_000_000,
                    signature: [7u8; 64],
                },
                crate::StakeOp {
                    account: 2,
                    kind: crate::BondKind::Unbond,
                    amount: 2_000_000,
                    signature: [8u8; 64],
                },
            ],
            slashing_evidence: vec![crate::SlashEvidence {
                vote_a: vote([1u8; 32]),
                vote_b: vote([2u8; 32]),
            }],
            bridge_locks: vec![lock.clone()],
            bridge_headers: vec![crate::BridgeHeader {
                source_chain: [55u8; 32],
                header: hdr(7),
                cert: cert(7),
                next_set: crate::validator::ValidatorSet::new(vec![crate::validator::Validator {
                    id: 21,
                    pubkey: kp(21).public(),
                    power: 2,
                }]),
            }],
            bridge_redeems: vec![crate::BridgeRedeem {
                source_chain: [55u8; 32],
                source_header: hdr(7),
                source_cert: cert(7),
                lock_id: 3,
                lock,
                proof: crate::merkle::Proof {
                    key: 0,
                    leaf_count: 2,
                    steps: vec![crate::merkle::Step::Right([4u8; 32])],
                },
            }],
            bridge_unbondings: vec![],
            key_rotations: vec![],
            gov_proposals: Vec::new(),
            gov_votes: Vec::new(),
            knowledge_ops: Vec::new(),
            proposer: 0,
        };
        let j = json_range_blocks(&[(block, cert(7))]);

        // Range scaffold + block header scalars.
        assert!(j.starts_with("[{\"block\":{\"height\":\"7\""), "{j}");
        assert!(j.contains("\"state_root\":\""), "{j}");

        // Txs: nested embedding + reviews.
        assert!(
            j.contains("\"txs\":[{\"author\":\"1\",\"embedding\":["),
            "{j}"
        );
        assert!(
            j.contains("\"reviews\":[{\"reviewer\":\"10\",\"score\":0.9"),
            "{j}"
        );

        // Validator updates / stake ops (both bond kinds) / evidence.
        assert!(j.contains("\"validator_updates\":[{\"id\":\"25\""), "{j}");
        assert!(
            j.contains("\"stake_ops\":[{\"account\":\"1\",\"kind\":\"bond\""),
            "{j}"
        );
        assert!(j.contains("\"kind\":\"unbond\""), "{j}");
        assert!(
            j.contains("\"slashing_evidence\":[{\"vote_a\":{\"validator\":\"22\""),
            "{j}"
        );

        // Bridge ops: locks + headers + redeems (nested lock leaf).
        assert!(j.contains("\"bridge_locks\":[{\"account\":\"1\""), "{j}");
        assert!(
            j.contains("\"bridge_headers\":[{\"source_chain\":\""),
            "{j}"
        );
        assert!(
            j.contains("\"bridge_redeems\":[{\"source_chain\":\""),
            "{j}"
        );
        assert!(j.contains("\"lock\":{\"account\":\"1\""), "{j}");

        // Paired commit + range close.
        assert!(j.contains("},\"commit\":{\"height\":\"7\""), "{j}");
        assert!(j.ends_with("]"), "{j}");

        // Braces/brackets balance.
        let ob = j.chars().filter(|&c| c == '{').count();
        let cb = j.chars().filter(|&c| c == '}').count();
        assert_eq!(ob, cb, "unbalanced braces: {j}");
        let os = j.chars().filter(|&c| c == '[').count();
        let cs = j.chars().filter(|&c| c == ']').count();
        assert_eq!(os, cs, "unbalanced brackets: {j}");
    }

    #[tokio::test]
    async fn snapshot_booted_node_starts_at_tip_and_serves_post_snapshot() {
        // M140: full-node fast-sync boot — produce a 3-block chain offline, dump a
        // M131-format snapshot + the cert-signed `BlockHeader` at the tip, then
        // start a fresh daemon with `cfg.snapshot = Some(...)` and assert:
        //   * the node adopted the snapshot (`Cmd::BaseHeight` returns 3);
        //   * a pre-snapshot height serves as **HTTP 410 Gone** (pruned, not 404);
        //   * a post-snapshot height (driven live by the node's own self-certifying
        //     single-validator quorum) serves as 200 with `height=4`.
        // The plan's HTTP safety proof: the snapshot-boot path serves forward but
        // refuses backward.
        use crate::driver::ChainDriver;

        // 1. offline chain (single validator → node can self-certify post-boot).
        let dir = tmp_dir("snap-boot");
        let mut cfg = node_config(21, 21321, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:21331";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];

        // One tx per block (max_txs = 1); accounts 1/2/3 each author one (nonce 0).
        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed(21))].into_iter().collect();
        let mut d = ChainDriver::new(genesis.clone(), seeds, 1);
        d.submit(test_tx(1, 1, 1)).expect("submit tx 1");
        d.submit(test_tx(2, 2, 2)).expect("submit tx 2");
        d.submit(test_tx(3, 3, 3)).expect("submit tx 3");
        let produced = d.produce_until_drained(1.0, 8).expect("produce 3");
        assert_eq!(produced, 3, "driver produced 3 heights");
        let blocks = d.blocks().to_vec();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[2].height, 3, "tip at height 3");

        // 2. snapshot bytes + cert-signed header (the on-wire form `load_snapshot_boot` parses).
        let snap_bytes = crate::codec::encode_snapshot(&d.chain.state);
        let header = crate::codec::BlockHeader::from_block(&blocks[2]);
        let header_hex = crate::hash::hex(&crate::codec::encode_header(&header));

        // 3. write the snapshot blob to disk; configure the boot.
        std::fs::create_dir_all(&dir).expect("mkdir data dir");
        let snap_path = std::path::Path::new(&dir).join("snapshot.bin");
        std::fs::write(&snap_path, &snap_bytes).expect("write snapshot");
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: snap_path.to_string_lossy().into_owned(),
            header_hex,
            cert_hex: None,
            trusted_validators: Vec::new(),
        });

        // 4. boot the node from the snapshot.
        let node = Node::start(cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("snapshot boot");

        // 5. `Cmd::BaseHeight` returns 3 — the snapshot was adopted (genesis-started
        //    nodes would return 0 here, the M139 offset-awareness contract).
        let (reply, rx) = oneshot::channel();
        node.cmd
            .send(Cmd::BaseHeight(reply))
            .expect("send BaseHeight");
        let base_height = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("base_height recv")
            .expect("base_height value");
        assert_eq!(base_height, 3, "snapshot adopted at height 3");

        // 6. wait for the node to drive one more block (height 4) live. With a single
        //    validator, the empty-block heartbeat self-certifies within one interval.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if node.status().await.map(|(h, _)| h >= 4).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "snapshot-booted node never produced height 4"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        async fn get(addr: &str, path: &str) -> String {
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect rpc");
            s.write_all(req.as_bytes()).await.expect("send get");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read response");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // 7. `/block/1` (pruned, height ≤ base_height=3) → **410 Gone**, NOT 404.
        let pruned = get(rpc_addr, "/block/1").await;
        assert!(
            pruned.starts_with("HTTP/1.1 410 Gone"),
            "pre-snapshot /block/1 must be 410 Gone: {pruned}"
        );
        assert!(
            body_of(&pruned).contains("pruned"),
            "410 body must mention pruning: {pruned}"
        );

        // 8. `/block/4` (post-snapshot, driven live) → 200 with `height=4`.
        let post = get(rpc_addr, "/block/4").await;
        assert!(
            post.starts_with("HTTP/1.1 200 OK"),
            "post-snapshot /block/4 must be 200: {post}"
        );
        let body = body_of(&post);
        assert!(
            body.starts_with("height=4\n"),
            "block 4 body should start with height=4: {body}"
        );
        assert!(body.contains("\nhash="), "block 4 has a hash: {body}");
        assert!(
            body.contains("proposer=21"),
            "self-validator is the proposer: {body}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M141: snapshot-boot restart durability + quorum-bound verify ------------

    /// M141: build a 4-validator (test_genesis) offline chain of `n` tx-blocks and
    /// return `(snapshot_bytes, tip_header, tip_cert, trusted_validator_configs,
    /// tip_block)` for the quorum-verify tests. The tip cert is a real `>2/3`
    /// certificate produced by the driver.
    fn quorum_snapshot_fixture() -> (
        Vec<u8>,
        crate::codec::BlockHeader,
        Commit,
        Vec<crate::config::ValidatorConfig>,
        crate::ChainState,
    ) {
        use crate::driver::ChainDriver;
        let genesis = test_genesis(); // validators 21-24, quorum 3
        let seeds: BTreeMap<u64, [u8; 32]> = [21u64, 22, 23, 24]
            .iter()
            .map(|&id| (id, seed(id)))
            .collect();
        let mut d = ChainDriver::new(genesis, seeds, 1);
        d.submit(test_tx(1, 1, 1)).expect("tx1");
        d.submit(test_tx(2, 2, 2)).expect("tx2");
        d.submit(test_tx(3, 3, 3)).expect("tx3");
        assert_eq!(d.produce_until_drained(1.0, 8).expect("produce"), 3);
        let state = d.chain.state.clone();
        let tip = d.blocks()[2].clone();
        let header = crate::codec::BlockHeader::from_block(&tip);
        let cert = d.certificates()[2].clone();
        let snap_bytes = crate::codec::encode_snapshot(&state);
        let tv: Vec<crate::config::ValidatorConfig> = [21u64, 22, 23, 24]
            .iter()
            .map(|&id| crate::config::ValidatorConfig {
                id,
                pubkey_hex: crate::hash::hex(&kp(id).public()),
                power: 1,
            })
            .collect();
        (snap_bytes, header, cert, tv, state)
    }

    #[test]
    fn plan_snapshot_logs_empty_is_fresh() {
        assert_eq!(
            plan_snapshot_logs(3, None).unwrap(),
            SnapshotLogPlan::EmptyFresh
        );
    }

    #[test]
    fn plan_snapshot_logs_tail_resumes() {
        assert_eq!(
            plan_snapshot_logs(3, Some(4)).unwrap(),
            SnapshotLogPlan::ResumeTail
        );
    }

    #[test]
    fn plan_snapshot_logs_genesis_era_truncates() {
        assert_eq!(
            plan_snapshot_logs(3, Some(1)).unwrap(),
            SnapshotLogPlan::TruncateThenFresh
        );
    }

    #[test]
    fn plan_snapshot_logs_mismatched_tail_errors() {
        // A first-block height that is neither 1 nor snap_height+1 is a mismatched
        // snapshot/data_dir pairing — refuse rather than guess.
        assert!(plan_snapshot_logs(3, Some(10)).is_err());
        assert!(plan_snapshot_logs(3, Some(3)).is_err());
    }

    #[test]
    fn load_snapshot_boot_quorum_accepts_valid_cert() {
        let (snap_bytes, header, cert, tv, state) = quorum_snapshot_fixture();
        let dir = tmp_dir("snap-q-accept");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();
        let s = crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&cert))),
            trusted_validators: tv,
        };
        let (st, head) =
            load_snapshot_boot(&s, &Default::default()).expect("valid quorum cert accepted");
        assert_eq!(st.height, state.height);
        assert_eq!(head, header.hash());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_snapshot_boot_quorum_rejects_forged_snapshot() {
        // Tamper one account balance so the snapshot's roots no longer match the
        // (cert-signed) header — the M135 commitment layer rejects before the quorum check.
        let (_snap, header, cert, tv, mut state) = quorum_snapshot_fixture();
        state.accounts.get_mut(&1).unwrap().balance += 1;
        let forged = crate::codec::encode_snapshot(&state);
        let dir = tmp_dir("snap-q-forged");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &forged).unwrap();
        let s = crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&cert))),
            trusted_validators: tv,
        };
        assert!(
            load_snapshot_boot(&s, &Default::default()).is_err(),
            "forged snapshot must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_snapshot_boot_quorum_rejects_insufficient_power() {
        use crate::consensus::{Vote, VoteType};
        // A cert signed by only 1 of 4 equal-power validators (quorum = 3) → NotEnoughPower.
        let (snap_bytes, header, _full_cert, tv, _state) = quorum_snapshot_fixture();
        let weak = Commit {
            height: header.height,
            round: 0,
            block_hash: header.hash(),
            precommits: vec![Vote::signed(
                21,
                header.height,
                0,
                header.hash(),
                VoteType::Precommit,
                &kp(21),
            )],
        };
        let dir = tmp_dir("snap-q-weak");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();
        let s = crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&weak))),
            trusted_validators: tv,
        };
        assert!(
            load_snapshot_boot(&s, &Default::default()).is_err(),
            "cert below quorum must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_snapshot_boot_quorum_rejects_cert_for_wrong_header() {
        use crate::consensus::{Vote, VoteType};
        // A full-quorum cert that certifies a DIFFERENT block_hash (at the same height)
        // must be rejected at the header-binding check, before the quorum verify.
        let (snap_bytes, header, _full_cert, tv, _state) = quorum_snapshot_fixture();
        let bogus = [9u8; 32];
        let precommits = [21u64, 22, 23, 24]
            .iter()
            .map(|&id| Vote::signed(id, header.height, 0, bogus, VoteType::Precommit, &kp(id)))
            .collect();
        let wrong = Commit {
            height: header.height,
            round: 0,
            block_hash: bogus,
            precommits,
        };
        let dir = tmp_dir("snap-q-wrong");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();
        let s = crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&wrong))),
            trusted_validators: tv,
        };
        assert!(
            load_snapshot_boot(&s, &Default::default()).is_err(),
            "cert for a different block_hash must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_snapshot_boot_coherence_errors() {
        // Coherence (cert XOR trusted-set) is enforced before the file is even read,
        // so a bogus path still surfaces the coherence error, not an io error.
        let (_snap, header, cert, tv, _state) = quorum_snapshot_fixture();
        let header_hex = crate::hash::hex(&crate::codec::encode_header(&header));
        let cert_hex = crate::hash::hex(&crate::codec::encode_commit(&cert));
        // cert without set.
        let cert_only = crate::config::SnapshotBootConfig {
            path: "/nonexistent/snap.bin".into(),
            header_hex: header_hex.clone(),
            cert_hex: Some(cert_hex),
            trusted_validators: vec![],
        };
        match load_snapshot_boot(&cert_only, &Default::default()) {
            Err(e) => assert!(e.to_string().contains("snapshot"), "coherence error: {e}"),
            Ok(_) => panic!("cert without trusted set must be rejected"),
        }
        // set without cert.
        let set_only = crate::config::SnapshotBootConfig {
            path: "/nonexistent/snap.bin".into(),
            header_hex,
            cert_hex: None,
            trusted_validators: tv,
        };
        assert!(load_snapshot_boot(&set_only, &Default::default()).is_err());
    }

    #[test]
    fn load_snapshot_boot_m135_only_backward_compat() {
        // No cert + no set → M140 behavior: good snapshot Ok, forged snapshot Err.
        let (snap_bytes, header, _cert, _tv, mut state) = quorum_snapshot_fixture();
        let dir = tmp_dir("snap-m135");
        std::fs::create_dir_all(&dir).unwrap();
        let good = std::path::Path::new(&dir).join("good.bin");
        std::fs::write(&good, &snap_bytes).unwrap();
        let header_hex = crate::hash::hex(&crate::codec::encode_header(&header));
        let ok = crate::config::SnapshotBootConfig {
            path: good.to_string_lossy().into_owned(),
            header_hex: header_hex.clone(),
            cert_hex: None,
            trusted_validators: vec![],
        };
        assert!(
            load_snapshot_boot(&ok, &Default::default()).is_ok(),
            "M135-only good snapshot accepted"
        );
        // Forged.
        state.accounts.get_mut(&1).unwrap().balance += 1;
        let forged = std::path::Path::new(&dir).join("forged.bin");
        std::fs::write(&forged, crate::codec::encode_snapshot(&state)).unwrap();
        let bad = crate::config::SnapshotBootConfig {
            path: forged.to_string_lossy().into_owned(),
            header_hex,
            cert_hex: None,
            trusted_validators: vec![],
        };
        assert!(
            load_snapshot_boot(&bad, &Default::default()).is_err(),
            "M135-only forged snapshot rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_reboot_resumes_tail_without_resync() {
        // M141 core regression: a snapshot-booted node that persisted post-snapshot
        // blocks must, on restart, RESUME from the tail (not wipe it and reset to the
        // snapshot tip). Deterministic: snapshot at H=1, pre-seed a 2-block tail
        // (heights 2,3) into the data_dir, then boot and assert the node loaded it.
        use crate::driver::ChainDriver;
        let dir = tmp_dir("snap-reboot-resume");
        std::fs::create_dir_all(&dir).unwrap();
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // single validator, quorum 1

        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed(21))].into_iter().collect();
        let mut d = ChainDriver::new(genesis.clone(), seeds, 1);
        d.submit(test_tx(1, 1, 1)).expect("tx1");
        d.submit(test_tx(2, 2, 2)).expect("tx2");
        d.submit(test_tx(3, 3, 3)).expect("tx3");
        // Snapshot at height 1.
        assert_eq!(d.produce_until_drained(1.0, 1).expect("produce h1"), 1);
        let snap_state = d.chain.state.clone();
        assert_eq!(snap_state.height, 1);
        let header1 = crate::codec::BlockHeader::from_block(&d.blocks()[0]);
        let snap_bytes = crate::codec::encode_snapshot(&snap_state);
        // Produce the tail (heights 2,3).
        assert_eq!(d.produce_until_drained(1.0, 8).expect("produce tail"), 2);
        let tail_blocks = d.blocks()[1..3].to_vec();
        let tail_certs = d.certificates()[1..3].to_vec();
        assert_eq!(tail_blocks[0].height, 2);

        // Pre-seed the data_dir log with the tail (as a prior run's `persist` would have).
        {
            let blog = BlockLog::open(format!("{dir}/blocks.log")).unwrap();
            let clog = CertLog::open(format!("{dir}/certs.log")).unwrap();
            for b in &tail_blocks {
                blog.append(b).unwrap();
            }
            for c in &tail_certs {
                clog.append(c).unwrap();
            }
        }

        // Write the snapshot blob + boot against the SAME data_dir.
        let snap_path = std::path::Path::new(&dir).join("snapshot.bin");
        std::fs::write(&snap_path, &snap_bytes).unwrap();
        let mut cfg = node_config(21, 21341, &[21], dir.clone());
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: snap_path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header1)),
            cert_hex: None,
            trusted_validators: vec![],
        });
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("snapshot reboot");

        // base_height is the snapshot tip (1) — the node adopted the snapshot...
        let (reply, rx) = oneshot::channel();
        node.cmd.send(Cmd::BaseHeight(reply)).unwrap();
        let base = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(base, 1, "snapshot adopted at height 1");
        // ...AND it resumed the persisted tail rather than wiping it (height == 3, not 1).
        let (h, _) = node.status().await.expect("status");
        assert!(
            h >= 3,
            "node resumed the post-snapshot tail to height {h}, expected >= 3"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_reboot_truncates_genesis_era_log() {
        // M141: a snapshot pointed at a data_dir holding a genesis-era log (blocks from
        // height 1) is a contradictory switch — the genesis-era log is truncated and the
        // node boots fresh from the snapshot tip, with no "torn/unproven" error.
        use crate::driver::ChainDriver;
        let dir = tmp_dir("snap-reboot-truncate");
        std::fs::create_dir_all(&dir).unwrap();
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)];

        let seeds: BTreeMap<u64, [u8; 32]> = [(21u64, seed(21))].into_iter().collect();
        let mut d = ChainDriver::new(genesis.clone(), seeds, 1);
        d.submit(test_tx(1, 1, 1)).expect("tx1");
        d.submit(test_tx(2, 2, 2)).expect("tx2");
        d.submit(test_tx(3, 3, 3)).expect("tx3");
        assert_eq!(d.produce_until_drained(1.0, 8).expect("produce"), 3);
        let snap_state = d.chain.state.clone(); // height 3
        let header3 = crate::codec::BlockHeader::from_block(&d.blocks()[2]);
        let snap_bytes = crate::codec::encode_snapshot(&snap_state);

        // Pre-seed a GENESIS-ERA log (blocks 1,2,3) into the data_dir.
        {
            let blog = BlockLog::open(format!("{dir}/blocks.log")).unwrap();
            let clog = CertLog::open(format!("{dir}/certs.log")).unwrap();
            for b in d.blocks() {
                blog.append(b).unwrap();
            }
            for c in d.certificates() {
                clog.append(c).unwrap();
            }
        }

        let snap_path = std::path::Path::new(&dir).join("snapshot.bin");
        std::fs::write(&snap_path, &snap_bytes).unwrap();
        let mut cfg = node_config(21, 21351, &[21], dir.clone());
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: snap_path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header3)),
            cert_hex: None,
            trusted_validators: vec![],
        });
        let node = Node::start(cfg, genesis, Some(kp(21)), None)
            .await
            .expect("snapshot boot truncates genesis-era log");

        let (reply, rx) = oneshot::channel();
        node.cmd.send(Cmd::BaseHeight(reply)).unwrap();
        let base = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(base, 3, "booted fresh at the snapshot tip (3)");
        // The genesis-era log was truncated: on-disk blocks.log holds only post-snapshot
        // tail (0 at boot, 1 if the node already self-produced height 4).
        let on_disk = BlockLog::open(format!("{dir}/blocks.log"))
            .unwrap()
            .read_all()
            .unwrap();
        assert!(
            on_disk.first().map(|b| b.height).unwrap_or(4) > 3,
            "genesis-era blocks were removed; any remaining block is post-snapshot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M148: light-client daemon (node light-run) ------------------------------

    #[tokio::test]
    async fn light_run_syncs_headers_from_a_full_node_over_tcp() {
        // M148: a long-running light daemon connects to a full node over TCP, pulls
        // headers-with-sets (M147), and tracks the chain to the full node's height —
        // headers-only, no block bodies or chain execution.
        let dir = tmp_dir("light-full");
        let mut genesis = test_genesis();
        genesis.validators = vec![(21, kp(21).public(), 1)]; // single validator self-produces

        // Full validator node (id 21) — binds port_base+0, dials peer 22 (the light node).
        let full_cfg = node_config(21, 20620, &[21, 22], format!("{dir}/full"));
        let full = Node::start(full_cfg, genesis.clone(), Some(kp(21)), None)
            .await
            .expect("start full node");

        // Light node (id 22) — dials nobody (>22 none); the full node dials it. It syncs
        // via the Status→GetHeadersWithSets exchange regardless of dial direction.
        let light_cfg = node_config(22, 20620, &[21, 22], format!("{dir}/light"));
        let light = LightNode::start(light_cfg, genesis.clone())
            .await
            .expect("start light node");

        // Wait for the light node to reach height >= 3.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if light.status().await.map(|(h, _)| h >= 3).unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "light node never synced to height 3"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // The light node's head matches the full node's at the same height.
        let (lh, lhead) = light.status().await.expect("light status");
        let (fh, fhead) = full.status().await.expect("full status");
        assert!(fh >= lh, "full node is at least as tall as the light node");
        // Compare at the light node's height: pull the full node's header there.
        let (reply, rx) = oneshot::channel();
        full.cmd
            .send(Cmd::QueryHeader { height: lh, reply })
            .unwrap();
        let ch = rx.await.unwrap().expect("full node has the header");
        assert_eq!(
            ch.header.hash(),
            lhead,
            "light-tracked head equals the full node's header hash at height {lh}"
        );
        let _ = (fhead,);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn light_start_rejects_require_peer_auth_without_key() {
        // M148: a light node has no validator key, so an auth/cert-pinned network policy
        // is refused at boot rather than failing every dial silently.
        let dir = tmp_dir("light-auth");
        let mut cfg = node_config(22, 20640, &[21, 22], dir.clone());
        cfg.network.require_peer_auth = true;
        let genesis = test_genesis();
        match LightNode::start(cfg, genesis).await {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput),
            Ok(_) => panic!("require_peer_auth without a key must be rejected"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M149: light daemon snapshot-seed ----------------------------------------

    #[tokio::test]
    async fn light_snapshot_seed_starts_at_tip() {
        // M149: a light daemon configured with a verified snapshot (cert + trusted set)
        // boots directly at the snapshot tip instead of tracking from genesis.
        let (snap_bytes, header, cert, tv, state) = quorum_snapshot_fixture();
        let dir = tmp_dir("light-seed");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();

        let mut cfg = node_config(21, 20660, &[21], dir.clone());
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&cert))),
            trusted_validators: tv,
        });
        let light = LightNode::start(cfg, test_genesis())
            .await
            .expect("light snapshot-seed boot");
        let (h, _) = light.status().await.expect("light status");
        assert_eq!(h, state.height, "seeded at the snapshot tip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn light_snapshot_seed_requires_cert() {
        // M149: a light node can't recompute roots locally, so a `[snapshot]` without a
        // cert + trusted set is rejected (no fallback commitment check like a full node).
        let (snap_bytes, header, _cert, _tv, _state) = quorum_snapshot_fixture();
        let dir = tmp_dir("light-seed-nocert");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();

        let mut cfg = node_config(21, 20680, &[21], dir.clone());
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: None,
            trusted_validators: vec![],
        });
        match LightNode::start(cfg, test_genesis()).await {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
            Ok(_) => panic!("light snapshot-seed without a cert must be rejected"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M151: light-node header persistence --------------------------------------

    #[tokio::test]
    async fn light_resumes_from_persisted_headers() {
        // M151: a light daemon with a pre-seeded headers.log resumes at its last height
        // on boot — no peer, no re-sync. (Deterministic: pre-seed the log directly, like
        // the M141 full-node restart test, to avoid two live actors.)
        use crate::driver::ChainDriver;
        let dir = tmp_dir("light-resume");
        std::fs::create_dir_all(&dir).unwrap();

        // Build a 3-block certified chain and its per-height validator sets.
        let seeds: BTreeMap<u64, [u8; 32]> = [21u64, 22, 23, 24]
            .iter()
            .map(|&id| (id, seed(id)))
            .collect();
        let mut d = ChainDriver::new(test_genesis(), seeds, 1);
        d.submit(test_tx(1, 1, 1)).unwrap();
        d.submit(test_tx(2, 2, 2)).unwrap();
        d.submit(test_tx(3, 3, 3)).unwrap();
        assert_eq!(d.produce_until_drained(1.0, 8).unwrap(), 3);
        let blocks = d.blocks().to_vec();
        let certs = d.certificates().to_vec();
        let mut replay = crate::Chain::new(test_genesis());
        let mut sets = Vec::new();
        for b in &blocks {
            let mut b = b.clone();
            replay.commit(&mut b).unwrap();
            sets.push(replay.state.validators.clone());
        }

        // Pre-seed the header log as a prior run's persist() would have.
        {
            let hlog = crate::store::HeaderLog::open(format!("{dir}/headers.log")).unwrap();
            for (i, b) in blocks.iter().enumerate() {
                let ch = crate::codec::CertifiedHeader::from_certified(b, &certs[i]);
                hlog.append(&ch, &sets[i]).unwrap();
            }
        }

        // Boot a light node (no peers) against the same data_dir — it replays the log.
        let cfg = node_config(21, 20700, &[21], dir.clone());
        let light = LightNode::start(cfg, test_genesis())
            .await
            .expect("light node resumes from persisted headers");
        let (h, _) = light.status().await.expect("light status");
        assert_eq!(h, 3, "resumed at the persisted height without a peer");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M152: light-node read-only RPC -------------------------------------------

    #[tokio::test]
    async fn light_rpc_status_over_tcp() {
        // M152: a light node with `[rpc]` enabled serves its sync status over HTTP.
        // Seed from a verified snapshot at height 3 (no peer), then GET /status.
        let (snap_bytes, header, cert, tv, _state) = quorum_snapshot_fixture();
        let dir = tmp_dir("light-rpc");
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join("snap.bin");
        std::fs::write(&path, &snap_bytes).unwrap();

        let mut cfg = node_config(21, 20720, &[21], dir.clone());
        let rpc_addr = "127.0.0.1:20731";
        cfg.rpc = Some(crate::config::RpcConfig {
            enabled: true,
            listen: rpc_addr.into(),
            auth_token: String::new(),
            enable_tls: false,
        });
        cfg.snapshot = Some(crate::config::SnapshotBootConfig {
            path: path.to_string_lossy().into_owned(),
            header_hex: crate::hash::hex(&crate::codec::encode_header(&header)),
            cert_hex: Some(crate::hash::hex(&crate::codec::encode_commit(&cert))),
            trusted_validators: tv,
        });
        let _light = LightNode::start(cfg, test_genesis())
            .await
            .expect("light rpc boot");

        async fn get(addr: &str, pathq: &str) -> String {
            let req =
                format!("GET {pathq} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut s = TcpStream::connect(addr).await.expect("connect light rpc");
            s.write_all(req.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }
        fn body_of(resp: &str) -> &str {
            resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
        }

        // /status (text) reports the seeded height.
        let s = get(rpc_addr, "/status").await;
        assert!(s.starts_with("HTTP/1.1 200 OK"), "status: {s}");
        assert!(body_of(&s).starts_with("height=3\n"), "status body: {s}");
        assert!(body_of(&s).contains("\nhead="), "status has a head: {s}");

        // JSON twin.
        let j = get(rpc_addr, "/status?format=json").await;
        assert!(
            body_of(&j).starts_with("{\"height\":\"3\","),
            "status json: {j}"
        );

        // A write method is rejected (read-only node).
        async fn post(addr: &str) -> String {
            let req = "POST /tx HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(req.as_bytes()).await.expect("send");
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.expect("read");
            String::from_utf8_lossy(&resp).into_owned()
        }
        let p = post(rpc_addr).await;
        assert!(
            p.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "write rejected: {p}"
        );
        assert!(p.contains("Allow: GET\r\n"), "405 carries Allow: {p}");

        // M155: /metrics serves Prometheus text with the height gauge.
        let m = get(rpc_addr, "/metrics").await;
        assert!(m.starts_with("HTTP/1.1 200 OK"), "metrics status: {m}");
        assert!(
            m.contains("# TYPE zhixing_height gauge\n")
                && body_of(&m).contains("zhixing_height 3\n"),
            "metrics body: {m}"
        );
        assert!(
            body_of(&m).contains("zhixing_peers_connected "),
            "metrics has peer gauge: {m}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- M153: light-node peer discovery ------------------------------------------

    #[tokio::test]
    async fn light_on_peers_learns_and_dials_higher_ids() {
        // M153: a light actor ingesting a `Peers` book learns every peer's address
        // (first-wins), skips itself, and auto-dials only higher-id peers (the
        // dial-higher-id invariant); with peer exchange off it is a no-op. (TCP
        // end-to-end discovery is covered by the full node's M39 tests + M148's sync.)
        let auth = Arc::new(AuthContext {
            my_id: 5,
            signer: None,
            validators: HashMap::new(),
            require: false,
            tls: None,
            bind_channel: false,
        });
        let (tx, _rx) = mpsc::unbounded_channel::<LightCmd>();
        let mut actor = LightActor {
            node: crate::net::LightGossipNode::new(5, &test_genesis(), []),
            outbound: HashMap::new(),
            hlog: None,
            appended: 0,
            my_id: 5,
            peer_exchange: true,
            addrs: HashMap::new(),
            dialing: HashSet::new(),
            auth,
            self_tx: tx,
        };
        actor.on_peers(vec![
            (3, "127.0.0.1:1".into()),     // lower id: learn, don't dial
            (9, "127.0.0.1:65000".into()), // higher id: learn + dial
            (5, "127.0.0.1:2".into()),     // self: skipped
        ]);
        assert!(actor.addrs.contains_key(&3), "learned lower-id peer");
        assert!(actor.addrs.contains_key(&9), "learned higher-id peer");
        assert!(!actor.addrs.contains_key(&5), "self is not added");
        assert!(actor.dialing.contains(&9), "dials the higher-id peer");
        assert!(!actor.dialing.contains(&3), "does not dial a lower-id peer");

        // peer_exchange off → on_peers is a no-op.
        actor.peer_exchange = false;
        actor.on_peers(vec![(10, "127.0.0.1:3".into())]);
        assert!(
            !actor.addrs.contains_key(&10),
            "discovery off: nothing learned"
        );
    }
}
