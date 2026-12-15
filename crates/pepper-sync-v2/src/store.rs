//! Persistent v2 wallet state (one file beside the wallet)
//!
//! - resume point: history below a segment boundary `F` (trees, held subtree roots, notes, coins up to `F − 1`),
//!   advanced after every scanned and retrieved pass
//! - latest view: notes, coins, spends and mempool at the synced tip (views only; the tip range is rescanned by
//!   every session)
//! - layout: `MAGIC`, version byte, then sections in the repo's `zcash_encoding` / little-endian style
//! - writes: `.tmp` sibling, fsync, rename, directory fsync (zingolib `lightclient/save.rs` protocol)

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use std::hash::Hasher as _;

use byteorder::{LittleEndian, ReadBytesExt as _, WriteBytesExt as _};
use incrementalmerkletree::Position;
use siphasher::sip128::{Hasher128 as _, SipHasher24};
use zcash_encoding::{Optional, Vector};
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_protocol::consensus::{self, NetworkUpgrade};
use zcash_protocol::{ShieldedPool, consensus::BlockHeight};
use zip32::{AccountId, Scope};
use zl_common::{serialization::read_version, wallet::ShardTrees};

use crate::{
    client::SubtreeRoot,
    filter::{TransparentOutPoint, TransparentQuery},
    full::MEMO_SIZE,
    scan::{KeyOwner, MempoolTx, NoteWitness, ReceivedNote, Spendability},
    segment::scanned_height,
    transparent::{TransparentCoin, TransparentSpend},
    tree::{NODE_BYTES, NodeBytes, TREE_DEPTH, TreeNode},
};

const MAGIC: &[u8; 4] = b"LCP2";
const STORE_VERSION: u8 = 1;
/// Resume-point section version, independent of [`STORE_VERSION`]
const RESUME_VERSION: u8 = 1;

const WITNESSED: u8 = 0;
const SPENT: u8 = 1;
const ABOVE_ANCHOR: u8 = 2;
const SUBTREE_UNSCANNED: u8 = 3;
const UNCHECKED: u8 = 4;
const TMP_EXTENSION: &str = "tmp";

/// Unspent value per pool at the synced tip, zatoshis
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Balance {
    pub sapling: u64,
    pub orchard: u64,
    pub ironwood: u64,
    pub transparent: u64,
}

/// Wallet state at the synced tip (views; rebuilt by every sync)
///
/// - `tip_hash`: internal byte order
/// - `anchor_roots`: per pool (Sapling, Orchard, Ironwood)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LatestView {
    pub tip: Option<BlockHeight>,
    pub tip_hash: Vec<u8>,
    pub anchor: Option<BlockHeight>,
    pub anchor_roots: [Option<NodeBytes>; 3],
    pub notes: Vec<ReceivedNote>,
    pub coins: Vec<TransparentCoin>,
    pub spends: Vec<TransparentSpend>,
    pub mempool: Vec<MempoolTx>,
}

/// History below segment boundary `height`: every block below it scanned and retrieved
///
/// - `prev_hash`: block `height − 1`, internal byte order (next scan's first block chains to it)
/// - `roots`: per pool (Sapling, Orchard, Ironwood)
pub(crate) struct ResumePoint {
    pub(crate) height: u64,
    pub(crate) prev_hash: Vec<u8>,
    pub(crate) trees: ShardTrees,
    pub(crate) roots: [Vec<SubtreeRoot>; 3],
    pub(crate) notes: Vec<ReceivedNote>,
    pub(crate) coins: Vec<TransparentCoin>,
    pub(crate) spends: Vec<TransparentSpend>,
    pub(crate) anchor: Option<BlockHeight>,
    pub(crate) outputs_scanned: [u64; 3],
    pub(crate) transparent_hits: Vec<BlockHeight>,
    pub(crate) filters_matched: u64,
    pub(crate) filters_absent: u64,
}

/// Identity the store was built from (a change needs a rescan from the birthday)
///
/// - SipHash-2-4, zero key, over `(account, Sapling DFVK, Orchard FVK)` sorted by account, then every
///   watched transparent script sorted lexicographically (the keys scanning uses; change detection, not
///   secrecy). Outpoints are excluded: they grow during a normal sync as coins are discovered, so they are
///   sync progress, not sync identity.
pub(crate) type KeysFingerprint = [u8; 16];

pub(crate) fn keys_fingerprint(
    ufvks: &[(AccountId, UnifiedFullViewingKey)],
    transparent: &TransparentQuery,
) -> KeysFingerprint {
    let mut sorted = ufvks
        .iter()
        .map(|(account, ufvk)| {
            (
                u32::from(*account),
                ufvk.sapling().map(|dfvk| dfvk.to_bytes().to_vec()),
                ufvk.orchard().map(|fvk| fvk.to_bytes().to_vec()),
            )
        })
        .collect::<Vec<_>>();
    sorted.sort();
    let mut hasher = SipHasher24::new();
    for (account, sapling, orchard) in sorted {
        hasher.write(&account.to_le_bytes());
        for key in [sapling, orchard] {
            hasher.write(&[u8::from(key.is_some())]);
            hasher.write(&key.unwrap_or_default());
        }
    }
    for script in transparent.scripts_sorted() {
        hasher.write(&(script.len() as u64).to_le_bytes());
        hasher.write(script);
    }
    let hash = hasher.finish128();
    let mut fingerprint = [0; 16];
    fingerprint[..8].copy_from_slice(&hash.h1.to_le_bytes());
    fingerprint[8..].copy_from_slice(&hash.h2.to_le_bytes());
    fingerprint
}

/// Persistent v2 wallet: `resume` = `(height, encoded ResumePoint)`, and latest view
#[derive(Clone, PartialEq, Eq)]
pub struct WalletStore {
    pub(crate) sapling_activation: u64,
    pub(crate) birthday: u64,
    pub(crate) keys: KeysFingerprint,
    pub(crate) resume: Option<(u64, Vec<u8>)>,
    pub(crate) latest: LatestView,
}

impl std::fmt::Debug for WalletStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletStore")
            .field("sapling_activation", &self.sapling_activation)
            .field("birthday", &self.birthday)
            .field("keys", &self.keys)
            .field(
                "resume",
                &self
                    .resume
                    .as_ref()
                    .map(|(height, bytes)| (height, bytes.len())),
            )
            .field("latest", &self.latest)
            .finish()
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn write_height<W: Write>(writer: &mut W, height: BlockHeight) -> io::Result<()> {
    writer.write_u32::<LittleEndian>(u32::from(height))
}

fn read_height<R: Read>(reader: &mut R) -> io::Result<BlockHeight> {
    reader.read_u32::<LittleEndian>().map(BlockHeight::from)
}

/// `u64` height field (anything past `u32` = no chain height)
fn read_chain_height<R: Read>(reader: &mut R) -> io::Result<u64> {
    let height = reader.read_u64::<LittleEndian>()?;
    match u32::try_from(height) {
        Ok(_) => Ok(height),
        Err(_) => Err(invalid(format!("height {height} out of range"))),
    }
}

fn read_array<R: Read, const N: usize>(reader: &mut R) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Stored pool byte = per-pool array slot
pub(crate) fn pool_byte(pool: ShieldedPool) -> u8 {
    match pool {
        ShieldedPool::Sapling => 0,
        ShieldedPool::Orchard => 1,
        ShieldedPool::Ironwood => 2,
    }
}

fn write_note<W: Write>(writer: &mut W, note: &ReceivedNote) -> io::Result<()> {
    writer.write_u8(pool_byte(note.pool))?;
    writer.write_u32::<LittleEndian>(u32::from(note.owner.account))?;
    writer.write_u8(match note.owner.scope {
        Scope::External => 0,
        Scope::Internal => 1,
    })?;
    write_height(writer, note.height)?;
    Vector::write(&mut *writer, &note.txid, |w, byte| w.write_u8(*byte))?;
    writer.write_u64::<LittleEndian>(u64::from(note.position))?;
    writer.write_u64::<LittleEndian>(note.value)?;
    writer.write_all(&note.commitment)?;
    writer.write_all(&note.nullifier)?;
    Optional::write(&mut *writer, note.spent_at, |w, height| {
        write_height(w, height)
    })?;
    Optional::write(&mut *writer, note.memo.as_ref(), |w, memo| {
        w.write_all(memo)
    })?;
    match &note.spendability {
        Spendability::Witnessed(witness) => {
            writer.write_u8(WITNESSED)?;
            for sibling in witness.siblings() {
                writer.write_all(&sibling)?;
            }
            Ok(())
        }
        Spendability::Spent => writer.write_u8(SPENT),
        Spendability::AboveAnchor => writer.write_u8(ABOVE_ANCHOR),
        Spendability::SubtreeUnscanned => writer.write_u8(SUBTREE_UNSCANNED),
        Spendability::Unchecked => writer.write_u8(UNCHECKED),
    }
}

fn read_path<R: Read, H: TreeNode>(
    reader: &mut R,
    position: Position,
) -> io::Result<incrementalmerkletree::MerklePath<H, TREE_DEPTH>> {
    let siblings = (0..TREE_DEPTH)
        .map(|_| {
            H::from_node_bytes(read_array(reader)?).ok_or_else(|| invalid("invalid witness node"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    incrementalmerkletree::MerklePath::from_parts(siblings, position)
        .map_err(|()| invalid("witness of another depth"))
}

fn read_note<R: Read>(reader: &mut R) -> io::Result<ReceivedNote> {
    let pool = match reader.read_u8()? {
        0 => ShieldedPool::Sapling,
        1 => ShieldedPool::Orchard,
        2 => ShieldedPool::Ironwood,
        other => return Err(invalid(format!("unknown pool {other}"))),
    };
    let account = AccountId::try_from(reader.read_u32::<LittleEndian>()?)
        .map_err(|_| invalid("account index out of range"))?;
    let scope = match reader.read_u8()? {
        0 => Scope::External,
        1 => Scope::Internal,
        other => return Err(invalid(format!("unknown scope {other}"))),
    };
    let mut note = ReceivedNote {
        pool,
        owner: KeyOwner { account, scope },
        height: read_height(reader)?,
        txid: Vector::read(&mut *reader, |r| r.read_u8())?,
        position: Position::from(reader.read_u64::<LittleEndian>()?),
        value: reader.read_u64::<LittleEndian>()?,
        commitment: read_array::<_, { NODE_BYTES }>(reader)?,
        nullifier: read_array::<_, { NODE_BYTES }>(reader)?,
        spent_at: Optional::read(&mut *reader, |r| read_height(r))?,
        memo: Optional::read(&mut *reader, |r| read_array::<_, MEMO_SIZE>(r))?,
        spendability: Spendability::Unchecked,
    };
    note.spendability = match (reader.read_u8()?, note.pool) {
        (WITNESSED, ShieldedPool::Sapling) => {
            Spendability::Witnessed(NoteWitness::Sapling(read_path(reader, note.position)?))
        }
        (WITNESSED, ShieldedPool::Orchard | ShieldedPool::Ironwood) => {
            Spendability::Witnessed(NoteWitness::Orchard(read_path(reader, note.position)?))
        }
        (SPENT, _) => Spendability::Spent,
        (ABOVE_ANCHOR, _) => Spendability::AboveAnchor,
        (SUBTREE_UNSCANNED, _) => Spendability::SubtreeUnscanned,
        (UNCHECKED, _) => Spendability::Unchecked,
        (other, _) => return Err(invalid(format!("unknown spendability {other}"))),
    };
    Ok(note)
}

fn write_root<W: Write>(writer: &mut W, root: &SubtreeRoot) -> io::Result<()> {
    writer.write_all(&root.root)?;
    write_height(writer, root.completing_height)
}

fn read_root<R: Read>(reader: &mut R) -> io::Result<SubtreeRoot> {
    Ok(SubtreeRoot {
        root: read_array(reader)?,
        completing_height: read_height(reader)?,
    })
}

fn write_outpoint<W: Write>(writer: &mut W, outpoint: &TransparentOutPoint) -> io::Result<()> {
    writer.write_all(&outpoint.txid)?;
    writer.write_u32::<LittleEndian>(outpoint.index)
}

fn read_outpoint<R: Read>(reader: &mut R) -> io::Result<TransparentOutPoint> {
    Ok(TransparentOutPoint {
        txid: read_array(reader)?,
        index: reader.read_u32::<LittleEndian>()?,
    })
}

fn write_coin<W: Write>(writer: &mut W, coin: &TransparentCoin) -> io::Result<()> {
    write_outpoint(writer, &coin.outpoint)?;
    write_height(writer, coin.height)?;
    writer.write_u64::<LittleEndian>(coin.value)?;
    Vector::write(&mut *writer, &coin.script, |w, byte| w.write_u8(*byte))?;
    Optional::write(&mut *writer, coin.spent_at, |w, height| {
        write_height(w, height)
    })
}

fn read_coin<R: Read>(reader: &mut R) -> io::Result<TransparentCoin> {
    Ok(TransparentCoin {
        outpoint: read_outpoint(reader)?,
        height: read_height(reader)?,
        value: reader.read_u64::<LittleEndian>()?,
        script: Vector::read(&mut *reader, |r| r.read_u8())?,
        spent_at: Optional::read(&mut *reader, |r| read_height(r))?,
    })
}

fn write_spend<W: Write>(writer: &mut W, spend: &TransparentSpend) -> io::Result<()> {
    write_outpoint(writer, &spend.outpoint)?;
    write_height(writer, spend.height)?;
    writer.write_all(&spend.txid)
}

fn read_spend<R: Read>(reader: &mut R) -> io::Result<TransparentSpend> {
    Ok(TransparentSpend {
        outpoint: read_outpoint(reader)?,
        height: read_height(reader)?,
        txid: read_array(reader)?,
    })
}

fn write_mempool_tx<W: Write>(writer: &mut W, tx: &MempoolTx) -> io::Result<()> {
    Vector::write(&mut *writer, &tx.txid, |w, byte| w.write_u8(*byte))?;
    for value in tx.received {
        writer.write_u64::<LittleEndian>(value)?;
    }
    writer.write_u64::<LittleEndian>(tx.notes_spent as u64)?;
    writer.write_u8(u8::from(tx.transparent))
}

fn read_mempool_tx<R: Read>(reader: &mut R) -> io::Result<MempoolTx> {
    let txid = Vector::read(&mut *reader, |r| r.read_u8())?;
    let mut received = [0; 3];
    for value in &mut received {
        *value = reader.read_u64::<LittleEndian>()?;
    }
    Ok(MempoolTx {
        txid,
        received,
        notes_spent: usize::try_from(reader.read_u64::<LittleEndian>()?)
            .map_err(|_| invalid("spent note count out of range"))?,
        transparent: reader.read_u8()? != 0,
    })
}

fn write_records<W: Write>(
    writer: &mut W,
    notes: &[ReceivedNote],
    coins: &[TransparentCoin],
    spends: &[TransparentSpend],
) -> io::Result<()> {
    Vector::write(&mut *writer, notes, write_note)?;
    Vector::write(&mut *writer, coins, write_coin)?;
    Vector::write(&mut *writer, spends, write_spend)
}

type Records = (
    Vec<ReceivedNote>,
    Vec<TransparentCoin>,
    Vec<TransparentSpend>,
);

fn read_records<R: Read>(reader: &mut R) -> io::Result<Records> {
    Ok((
        Vector::read(&mut *reader, read_note)?,
        Vector::read(&mut *reader, read_coin)?,
        Vector::read(&mut *reader, read_spend)?,
    ))
}

impl ResumePoint {
    /// `trees` borrowed mutably (`ShardTrees::write` swaps each tree out and back)
    pub(crate) fn encode(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let writer = &mut bytes;
        writer.write_u8(RESUME_VERSION)?;
        writer.write_u64::<LittleEndian>(self.height)?;
        Vector::write(&mut *writer, &self.prev_hash, |w, byte| w.write_u8(*byte))?;
        self.trees.write(&mut *writer)?;
        for roots in &self.roots {
            Vector::write(&mut *writer, roots, write_root)?;
        }
        write_records(writer, &self.notes, &self.coins, &self.spends)?;
        Optional::write(&mut *writer, self.anchor, |w, height| {
            write_height(w, height)
        })?;
        for outputs in self.outputs_scanned {
            writer.write_u64::<LittleEndian>(outputs)?;
        }
        Vector::write(&mut *writer, &self.transparent_hits, |w, height| {
            write_height(w, *height)
        })?;
        writer.write_u64::<LittleEndian>(self.filters_matched)?;
        writer.write_u64::<LittleEndian>(self.filters_absent)?;
        Ok(bytes)
    }

    pub(crate) fn decode(mut bytes: &[u8]) -> io::Result<Self> {
        let reader = &mut bytes;
        read_version(&mut *reader, "lcp v2 resume point", RESUME_VERSION)?;
        let height = read_chain_height(&mut *reader)?;
        let prev_hash = Vector::read(&mut *reader, |r| r.read_u8())?;
        let trees = ShardTrees::read(&mut *reader)?;
        let mut roots: [Vec<SubtreeRoot>; 3] = Default::default();
        for roots in &mut roots {
            *roots = Vector::read(&mut *reader, read_root)?;
        }
        let (notes, coins, spends) = read_records(reader)?;
        let anchor = Optional::read(&mut *reader, read_height)?;
        let mut outputs_scanned = [0; 3];
        for outputs in &mut outputs_scanned {
            *outputs = reader.read_u64::<LittleEndian>()?;
        }
        let point = Self {
            height,
            prev_hash,
            trees,
            roots,
            notes,
            coins,
            spends,
            anchor,
            outputs_scanned,
            transparent_hits: Vector::read(&mut *reader, read_height)?,
            filters_matched: reader.read_u64::<LittleEndian>()?,
            filters_absent: reader.read_u64::<LittleEndian>()?,
        };
        if !reader.is_empty() {
            return Err(invalid("trailing bytes after the resume point"));
        }
        Ok(point)
    }
}

impl WalletStore {
    /// Empty store: no resume point (next sync scans from the birthday's segment)
    pub(crate) fn new(sapling_activation: u64, birthday: u64, keys: KeysFingerprint) -> Self {
        Self {
            sapling_activation,
            birthday,
            keys,
            resume: None,
            latest: LatestView::default(),
        }
    }

    /// Views kept, history dropped: no resume point (trees, held roots), no witness, no anchor roots
    ///
    /// - for trees or roots a server contradicted (the next sync scans from the birthday, roots from index 0)
    pub(crate) fn without_history(self) -> Self {
        let notes = self.latest.notes.into_iter().map(|note| ReceivedNote {
            spendability: match note.spent_at {
                Some(_) => Spendability::Spent,
                None => Spendability::Unchecked,
            },
            ..note
        });
        Self {
            resume: None,
            latest: LatestView {
                anchor_roots: [None; 3],
                notes: notes.collect(),
                ..self.latest
            },
            ..self
        }
    }

    /// `true` when a sync with this identity can resume from this store (same network, birthday,
    /// viewing keys and watched transparent scripts).
    ///
    /// All four must match: a store built for a smaller transparent address set is NOT safe to
    /// resume from for a larger one — the history range it already marked settled was only ever
    /// checked against its own, smaller set, so a payment to a newly-derived address in that
    /// range would otherwise never be looked at again.
    pub fn can_resume_from<P: consensus::Parameters>(
        &self,
        params: &P,
        birthday: BlockHeight,
        ufvks: &[(AccountId, UnifiedFullViewingKey)],
        transparent: &TransparentQuery,
    ) -> bool {
        let sapling_activation = params
            .activation_height(NetworkUpgrade::Sapling)
            .map_or(0, u64::from);
        (self.sapling_activation, self.birthday, self.keys)
            == (
                sapling_activation,
                u64::from(birthday),
                keys_fingerprint(ufvks, transparent),
            )
    }

    /// Segment boundary the next sync scans from (`None`: from the birthday's segment)
    pub fn resume_height(&self) -> Option<BlockHeight> {
        self.resume
            .as_ref()
            .map(|(height, _)| scanned_height(*height))
    }

    pub fn latest(&self) -> &LatestView {
        &self.latest
    }

    /// Unspent notes and coins at the synced tip (mempool excluded; witnessed at the anchor or not)
    pub fn balance(&self) -> Balance {
        let unspent_notes = self
            .latest
            .notes
            .iter()
            .filter(|note| note.spent_at.is_none());
        let mut balance = Balance::default();
        for note in unspent_notes {
            match note.pool {
                ShieldedPool::Sapling => balance.sapling += note.value,
                ShieldedPool::Orchard => balance.orchard += note.value,
                ShieldedPool::Ironwood => balance.ironwood += note.value,
            }
        }
        balance.transparent = self
            .latest
            .coins
            .iter()
            .filter(|coin| coin.spent_at.is_none())
            .map(|coin| coin.value)
            .sum();
        balance
    }

    pub fn write<W: Write>(&self, mut writer: W) -> io::Result<()> {
        writer.write_all(MAGIC)?;
        writer.write_u8(STORE_VERSION)?;
        writer.write_u64::<LittleEndian>(self.sapling_activation)?;
        writer.write_u64::<LittleEndian>(self.birthday)?;
        writer.write_all(&self.keys)?;
        let latest = &self.latest;
        Optional::write(&mut writer, latest.tip, |w, height| write_height(w, height))?;
        Vector::write(&mut writer, &latest.tip_hash, |w, byte| w.write_u8(*byte))?;
        Optional::write(&mut writer, latest.anchor, |w, height| {
            write_height(w, height)
        })?;
        for root in latest.anchor_roots {
            Optional::write(&mut writer, root, |w, root| w.write_all(&root))?;
        }
        write_records(&mut writer, &latest.notes, &latest.coins, &latest.spends)?;
        Vector::write(&mut writer, &latest.mempool, |w, tx| {
            write_mempool_tx(w, tx)
        })?;
        Optional::write(&mut writer, self.resume.as_ref(), |w, (height, bytes)| {
            w.write_u64::<LittleEndian>(*height)?;
            Vector::write(w, bytes, |w, byte| w.write_u8(*byte))
        })
    }

    pub fn read<R: Read>(mut reader: R) -> io::Result<Self> {
        if read_array::<_, 4>(&mut reader)? != *MAGIC {
            return Err(invalid("not an lcp v2 wallet store"));
        }
        read_version(&mut reader, "lcp v2 wallet store", STORE_VERSION)?;
        let sapling_activation = read_chain_height(&mut reader)?;
        let birthday = read_chain_height(&mut reader)?;
        let keys = read_array(&mut reader)?;
        let tip = Optional::read(&mut reader, |r| read_height(r))?;
        let tip_hash = Vector::read(&mut reader, |r| r.read_u8())?;
        let anchor = Optional::read(&mut reader, |r| read_height(r))?;
        let mut anchor_roots = [None; 3];
        for root in &mut anchor_roots {
            *root = Optional::read(&mut reader, |r| read_array(r))?;
        }
        let (notes, coins, spends) = read_records(&mut reader)?;
        let mempool = Vector::read(&mut reader, read_mempool_tx)?;
        let resume = Optional::read(&mut reader, |r| {
            Ok((read_chain_height(r)?, Vector::read(r, |r| r.read_u8())?))
        })?;
        let mut rest = [0; 1];
        if reader.read(&mut rest)? != 0 {
            return Err(invalid("trailing bytes after the wallet store"));
        }
        Ok(Self {
            sapling_activation,
            birthday,
            keys,
            resume,
            latest: LatestView {
                tip,
                tip_hash,
                anchor,
                anchor_roots,
                notes,
                coins,
                spends,
                mempool,
            },
        })
    }

    /// `None` when no store file exists at `path`
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        match File::open(path) {
            Ok(file) => Self::read(io::BufReader::new(file)).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Atomic: a crash leaves the previous file readable at `path`
    pub fn save(&self, path: &Path) -> io::Result<()> {
        StagedWrite::stage(path, self)?.commit()
    }
}

/// Store bytes written and synced to the `.tmp` sibling, not yet renamed into place
pub(crate) struct StagedWrite {
    staged: PathBuf,
    path: PathBuf,
}

impl StagedWrite {
    pub(crate) fn stage(path: &Path, store: &WalletStore) -> io::Result<Self> {
        let staged = path.with_extension(match path.extension() {
            Some(extension) => format!("{}.{TMP_EXTENSION}", extension.to_string_lossy()),
            None => TMP_EXTENSION.to_string(),
        });
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&staged)?;
        let mut writer = BufWriter::new(file);
        store.write(&mut writer)?;
        writer
            .into_inner()
            .map_err(|error| error.into_error())?
            .sync_all()?;
        Ok(Self {
            staged,
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn commit(self) -> io::Result<()> {
        std::fs::rename(&self.staged, &self.path)?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            // directory fsync unsupported on some platforms (zingolib ignores the error too)
            let _ignored = File::open(parent).and_then(|directory| directory.sync_all());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
