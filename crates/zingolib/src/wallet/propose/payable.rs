use zcash_address::ZcashAddress;
use zcash_client_backend::zip321::TransactionRequest;
use zcash_protocol::consensus::{BlockHeight, Parameters};
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::{PoolType, ShieldedPool};
use zl_common::wallet;

use crate::wallet::error::ProposeSendError;

pub(super) trait Recipients {
    fn recipients(&self) -> impl Iterator<Item = &ZcashAddress>;
}

impl Recipients for TransactionRequest {
    fn recipients(&self) -> impl Iterator<Item = &ZcashAddress> {
        self.payments()
            .values()
            .map(|payment| payment.recipient_address())
    }
}

pub(super) struct SendMaxRequest {
    pub(super) address: ZcashAddress,
    pub(super) memo: Option<MemoBytes>,
}

impl Recipients for SendMaxRequest {
    fn recipients(&self) -> impl Iterator<Item = &ZcashAddress> {
        std::iter::once(&self.address)
    }
}

#[derive(Debug)]
pub(super) struct PayableRequest<R>(R);

impl<R: Recipients> PayableRequest<R> {
    pub(super) fn check(
        request: R,
        chain: &impl Parameters,
        target_height: BlockHeight,
    ) -> Result<Self, ProposeSendError> {
        let sapling_is_closed =
            !wallet::takes_payments(chain, target_height, ShieldedPool::Sapling);
        if sapling_is_closed && request.recipients().any(is_paid_in_sapling) {
            Err(ProposeSendError::SaplingPoolClosed)
        } else {
            Ok(Self(request))
        }
    }

    pub(super) fn into_request(self) -> R {
        self.0
    }
}

fn is_paid_in_sapling(recipient: &ZcashAddress) -> bool {
    recipient.can_receive_as(PoolType::SAPLING) && !recipient.can_receive_as(PoolType::ORCHARD)
}

#[cfg(test)]
mod tests {
    use zcash_protocol::consensus::{NetworkUpgrade, TEST_NETWORK};

    use super::*;
    use crate::testutils::lightclient::from_inputs::transaction_request_from_send_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::testutils::test_vectors::seeds;
    use crate::wallet::keys::unified::ReceiverSelection;

    const PAYMENT: u64 = 20_000;

    fn all_shielded_address() -> String {
        let mut wallet = SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED).build();
        let (_, address) = wallet
            .generate_unified_address(ReceiverSelection::all_shielded(), zip32::AccountId::ZERO)
            .expect("a wallet built from a seed derives every shielded receiver");
        address.encode(&wallet.chain_type())
    }

    fn check(recipients: &[&str], height: BlockHeight) -> Result<(), ProposeSendError> {
        let request = transaction_request_from_send_inputs(
            recipients
                .iter()
                .map(|recipient| (*recipient, PAYMENT, None))
                .collect(),
        )
        .expect("payments of a valid amount to a valid address form a request");
        PayableRequest::check(request, &TEST_NETWORK, height).map(|_| ())
    }

    #[test]
    fn only_a_recipient_paid_in_sapling_is_refused_and_only_from_nu8() {
        let nu8 = TEST_NETWORK
            .activation_height(NetworkUpgrade::Nu8)
            .expect("testnet activates NU8");
        let sapling = synthetic_wallet::external_address(PoolType::SAPLING);
        let orchard = synthetic_wallet::external_address(PoolType::ORCHARD);
        let transparent = synthetic_wallet::external_address(PoolType::Transparent);
        let tex = synthetic_wallet::external_tex_address();
        let all_shielded = all_shielded_address();

        for (recipients, refused_from_nu8) in [
            (vec![&*sapling], true),
            (vec![&*orchard, &*sapling], true),
            (vec![&*sapling, &*transparent], true),
            (vec![&*orchard], false),
            (vec![&*transparent], false),
            (vec![&*tex], false),
            (vec![&*all_shielded], false),
        ] {
            assert!(check(&recipients, nu8 - 1).is_ok(), "{recipients:?}");
            assert_eq!(
                matches!(
                    check(&recipients, nu8),
                    Err(ProposeSendError::SaplingPoolClosed)
                ),
                refused_from_nu8,
                "{recipients:?}"
            );
        }
    }
}
