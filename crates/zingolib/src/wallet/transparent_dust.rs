use zcash_client_backend::proposal::Step;
use zcash_keys::address::{Address, TransparentReceiver};
use zcash_primitives::transaction::fees::transparent::PQ_OUTPUT_DUST_THRESHOLD;
use zcash_protocol::PoolType;
use zcash_protocol::consensus::{BlockHeight, NetworkType, NetworkUpgrade, Parameters};
use zcash_protocol::value::Zatoshis;

use super::error::ProposeSendError;
use super::output::OutputRef;
use crate::config::ChainType;
use crate::data::proposal::ProportionalFeeProposal;

pub(crate) const LEGACY_OUTPUT_DUST_THRESHOLD: Zatoshis = Zatoshis::const_from_u64(54);

struct TransparentOutput {
    value: Zatoshis,
    threshold: Zatoshis,
}

fn transparent_threshold(address: &Address) -> Option<Zatoshis> {
    match address {
        Address::Transparent(_) | Address::Tex(_) => Some(LEGACY_OUTPUT_DUST_THRESHOLD),
        Address::Unified(unified) => unified.transparent().map(|receiver| match receiver {
            TransparentReceiver::Legacy(_) => LEGACY_OUTPUT_DUST_THRESHOLD,
            TransparentReceiver::PqP2sh(_) => PQ_OUTPUT_DUST_THRESHOLD,
        }),
        Address::Sapling(_) => None,
    }
}

pub(crate) fn minimum_payment_value(
    chain: &ChainType,
    target_height: BlockHeight,
    address: &Address,
) -> Option<Zatoshis> {
    let sapling_is_open = !chain.is_nu_active(NetworkUpgrade::Nu8, target_height);
    let pays_a_shielded_receiver = match address {
        Address::Unified(unified) => {
            unified.has_orchard() || (unified.has_sapling() && sapling_is_open)
        }
        Address::Sapling(_) => true,
        Address::Transparent(_) | Address::Tex(_) => false,
    };
    if pays_a_shielded_receiver {
        None
    } else {
        transparent_threshold(address)
    }
}

pub(crate) fn refuse_dust(value: Zatoshis, threshold: Zatoshis) -> Result<(), ProposeSendError> {
    if value < threshold {
        Err(ProposeSendError::TransparentDust { value, threshold })
    } else {
        Ok(())
    }
}

fn transparent_outputs(network: NetworkType, step: &Step<OutputRef>) -> Vec<TransparentOutput> {
    let payments = step.transaction_request().payments();
    let paid = step
        .payment_pools()
        .iter()
        .filter(|(_, pool)| **pool == PoolType::Transparent)
        .filter_map(|(index, _)| {
            let payment = payments.get(index)?;
            let threshold = payment
                .recipient_address()
                .clone()
                .convert_if_network::<Address>(network)
                .ok()
                .and_then(|address| transparent_threshold(&address))
                .unwrap_or(LEGACY_OUTPUT_DUST_THRESHOLD);
            Some(TransparentOutput {
                value: payment.amount()?,
                threshold,
            })
        });
    let change = step
        .balance()
        .proposed_change()
        .iter()
        .filter(|change| change.output_pool() == PoolType::Transparent)
        .map(|change| TransparentOutput {
            value: change.value(),
            threshold: LEGACY_OUTPUT_DUST_THRESHOLD,
        });
    paid.chain(change).collect()
}

pub(crate) fn refuse_transparent_dust(
    chain: &ChainType,
    proposal: ProportionalFeeProposal,
) -> Result<ProportionalFeeProposal, ProposeSendError> {
    proposal
        .steps()
        .iter()
        .flat_map(|step| transparent_outputs(chain.network_type(), step))
        .try_for_each(|output| refuse_dust(output.value, output.threshold))?;
    Ok(proposal)
}
