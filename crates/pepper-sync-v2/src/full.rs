//! Full blocks (`GetBlock`, `StreamTip`): compact view for scanning, full note decryption for memos

use orchard::{
    note::{ExtractedNoteCommitment, Nullifier},
    note_encryption::{CompactAction, IronwoodDomain, NoteBytesData, OrchardDomain},
};
use sapling_crypto::note_encryption::{
    SaplingDomain, Zip212Enforcement, try_sapling_note_decryption,
};
use zcash_note_encryption::{EphemeralKeyBytes, ShieldedOutput, try_note_decryption};

use crate::proto::{
    Block, CompactBlock, CompactOrchardAction, CompactSaplingOutput, CompactSaplingSpend,
    CompactTx, OrchardAction, SaplingOutput, Transaction,
};

const COMPACT_NOTE_SIZE: usize = 52;
const ENC_CIPHERTEXT_SIZE: usize = 580;
pub(crate) const MEMO_SIZE: usize = 512;

pub(crate) type Memo = [u8; MEMO_SIZE];

fn compact_tx(tx: &Transaction) -> Option<CompactTx> {
    let shielded = !(tx.spends.is_empty()
        && tx.outputs.is_empty()
        && tx.actions.is_empty()
        && tx.ironwood_actions.is_empty());
    let compact_action = |action: &OrchardAction| CompactOrchardAction {
        nullifier: action.nullifier.clone(),
        cmx: action.cmx.clone(),
        ephemeral_key: action.ephemeral_key.clone(),
        ciphertext: action
            .enc_ciphertext
            .get(..COMPACT_NOTE_SIZE)
            .unwrap_or(&action.enc_ciphertext)
            .to_vec(),
    };
    shielded.then(|| CompactTx {
        index: tx.index,
        txid: tx.txid.clone(),
        fee: tx.fee,
        spends: tx
            .spends
            .iter()
            .map(|spend| CompactSaplingSpend {
                nf: spend.nf.clone(),
            })
            .collect(),
        outputs: tx
            .outputs
            .iter()
            .map(|output| CompactSaplingOutput {
                cmu: output.cmu.clone(),
                ephemeral_key: output.ephemeral_key.clone(),
                ciphertext: output
                    .enc_ciphertext
                    .get(..COMPACT_NOTE_SIZE)
                    .unwrap_or(&output.enc_ciphertext)
                    .to_vec(),
            })
            .collect(),
        actions: tx.actions.iter().map(compact_action).collect(),
        ironwood_actions: tx.ironwood_actions.iter().map(compact_action).collect(),
    })
}

/// `CompactBlock` of `block` (ZIP "Blocks": one `CompactTx` per shielded transaction), no transparent filter
pub(crate) fn compact_block(block: &Block) -> CompactBlock {
    CompactBlock {
        height: block.height,
        hash: block.hash.clone(),
        prev_hash: block.prev_hash.clone(),
        time: block.time,
        vtx: block.vtx.iter().filter_map(compact_tx).collect(),
        chain_metadata: block.chain_metadata,
        tree_nodes: block.tree_nodes.clone(),
        frontiers: block.frontiers.clone(),
        transparent_filter: Vec::new(),
    }
}

struct FullSaplingOutput {
    ephemeral_key: EphemeralKeyBytes,
    cmu: sapling_crypto::note::ExtractedNoteCommitment,
    enc_ciphertext: NoteBytesData<ENC_CIPHERTEXT_SIZE>,
}

impl ShieldedOutput<SaplingDomain> for FullSaplingOutput {
    fn ephemeral_key(&self) -> EphemeralKeyBytes {
        self.ephemeral_key.clone()
    }

    fn cmstar(&self) -> &sapling_crypto::note::ExtractedNoteCommitment {
        &self.cmu
    }

    fn enc_ciphertext(&self) -> Option<&NoteBytesData<ENC_CIPHERTEXT_SIZE>> {
        Some(&self.enc_ciphertext)
    }

    fn enc_ciphertext_compact(&self) -> NoteBytesData<COMPACT_NOTE_SIZE> {
        NoteBytesData(
            self.enc_ciphertext.0[..COMPACT_NOTE_SIZE]
                .try_into()
                .expect("COMPACT_NOTE_SIZE <= ENC_CIPHERTEXT_SIZE"),
        )
    }
}

/// Full Orchard-pool or Ironwood-pool action output (no proof or signature)
struct FullAction {
    compact: CompactAction,
    cmx: ExtractedNoteCommitment,
    enc_ciphertext: NoteBytesData<ENC_CIPHERTEXT_SIZE>,
}

macro_rules! full_action_output {
    ($domain:ty) => {
        impl ShieldedOutput<$domain> for FullAction {
            fn ephemeral_key(&self) -> EphemeralKeyBytes {
                ShieldedOutput::<$domain>::ephemeral_key(&self.compact)
            }

            fn cmstar(&self) -> &ExtractedNoteCommitment {
                &self.cmx
            }

            fn enc_ciphertext(&self) -> Option<&NoteBytesData<ENC_CIPHERTEXT_SIZE>> {
                Some(&self.enc_ciphertext)
            }

            fn enc_ciphertext_compact(&self) -> NoteBytesData<COMPACT_NOTE_SIZE> {
                ShieldedOutput::<$domain>::enc_ciphertext_compact(&self.compact)
            }
        }
    };
}
full_action_output!(OrchardDomain);
full_action_output!(IronwoodDomain);

fn full_action(action: &OrchardAction) -> Option<FullAction> {
    let cmx =
        ExtractedNoteCommitment::from_bytes(&action.cmx.clone().try_into().ok()?).into_option()?;
    let compact = CompactAction::from_parts(
        Nullifier::from_bytes(&action.nullifier.clone().try_into().ok()?).into_option()?,
        cmx,
        EphemeralKeyBytes(action.ephemeral_key.clone().try_into().ok()?),
        action
            .enc_ciphertext
            .get(..COMPACT_NOTE_SIZE)?
            .try_into()
            .ok()?,
    );
    Some(FullAction {
        compact,
        cmx,
        enc_ciphertext: NoteBytesData(action.enc_ciphertext.clone().try_into().ok()?),
    })
}

/// Value and memo of a Sapling output to `ivk` (`None`: not decryptable by `ivk` or malformed)
pub(crate) fn decrypt_sapling(
    ivk: &sapling_crypto::keys::PreparedIncomingViewingKey,
    output: &SaplingOutput,
    zip212: Zip212Enforcement,
) -> Option<(u64, Memo)> {
    let cmu = sapling_crypto::note::ExtractedNoteCommitment::from_bytes(
        &output.cmu.clone().try_into().ok()?,
    )
    .into_option()?;
    let full = FullSaplingOutput {
        ephemeral_key: EphemeralKeyBytes(output.ephemeral_key.clone().try_into().ok()?),
        cmu,
        enc_ciphertext: NoteBytesData(output.enc_ciphertext.clone().try_into().ok()?),
    };
    try_sapling_note_decryption(ivk, &full, zip212)
        .map(|(note, _, memo)| (note.value().inner(), memo))
}

/// Value and memo of an Orchard-pool action to `ivk` (`ironwood` selects the Ironwood-pool domain)
pub(crate) fn decrypt_action(
    ivk: &orchard::keys::PreparedIncomingViewingKey,
    action: &OrchardAction,
    ironwood: bool,
) -> Option<(u64, Memo)> {
    let full = full_action(action)?;
    let decrypted = if ironwood {
        let domain = IronwoodDomain::for_compact_action(&full.compact);
        try_note_decryption(&domain, ivk, &full)
    } else {
        let domain = OrchardDomain::for_compact_action(&full.compact);
        try_note_decryption(&domain, ivk, &full)
    };
    decrypted.map(|(note, _, memo)| (note.value().inner(), memo))
}
