//! `LightClient` function `do_propose` generates a proposal to send to specified addresses.
//!
//! # A stored proposal holds sync paused
//!
//! Every `propose_*` method stores the proposal it creates and pauses a
//! running sync engine for as long as the proposal is stored, so the wallet
//! state it selected against cannot shift under it. The pause ends only when
//! the consumer settles the proposal, one of:
//!
//! - **confirm** it with [`LightClient::send_stored_proposal`] or
//!   [`LightClient::calculate_stored_proposal`], or
//! - **decline** it with [`LightClient::clear_proposal`].
//!
//! Nothing else resumes the engine: a continuous sync session under an
//! unsettled proposal stops scanning and stops publishing status until one
//! of those is called (issue #3104). A consumer that only wants to show a
//! fee must not propose. The previews [`LightClient::preview_send`],
//! [`LightClient::preview_send_all_shielded_funds`] and [`LightClient::preview_shield`]
//! return the proposal without storing it, and [`LightClient::max_send_value`]
//! its sendable amount: none of them pauses anything.

use zcash_address::ZcashAddress;
use zcash_client_backend::data_api::error::Error as ProposalError;
use zcash_client_backend::proposal::ProposalError as StepError;
use zcash_client_backend::zip321::TransactionRequest;
use zcash_keys::address::Address;
use zcash_protocol::value::Zatoshis;

use crate::data::proposal::OpReturnProposal;
use crate::data::proposal::ProportionalFeeProposal;
use crate::data::proposal::ProportionalFeeShieldProposal;
use crate::data::proposal::ZingoProposal;
use crate::data::receivers::Receiver;
use crate::data::receivers::transaction_request_from_receivers;
use crate::lightclient::LightClient;
use crate::lightclient::error::{LightClientError, SendError};
use crate::wallet::error::ProposeSendError;
use crate::wallet::error::ProposeShieldError;
use crate::wallet::error::WalletError;
use crate::wallet::propose::recipient_amount;
use crate::wallet::transparent::OpReturnData;

impl LightClient {
    /// Creates and stores a proposal from a transaction request.
    ///
    /// Pauses the sync engine before the first wallet read and holds that
    /// pause beside the stored proposal, so the state the proposal
    /// selected against cannot shift before the send builds it. A proposal
    /// that fails to come into existence releases the pause on the way
    /// out, restoring the engine to the mode it was found in.
    ///
    /// The caller must settle the stored proposal to let sync resume:
    /// confirm it with [`Self::send_stored_proposal`] or
    /// [`Self::calculate_stored_proposal`], or decline it with
    /// [`Self::clear_proposal`]. To show a fee without proposing, use
    /// [`Self::preview_send`] (see the module docs).
    pub async fn propose_send(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let minted = self.hold_proposal_pause();
        let result = {
            let mut wallet = self.wallet().write().await;
            wallet
                .create_send_proposal(request, account_id)
                .inspect(|proposal| {
                    wallet.store_proposal(ZingoProposal::Send {
                        proposal: proposal.clone(),
                        sending_account: account_id,
                    });
                })
        };
        if result.is_err() && minted {
            self.release_proposal_pause(true);
        }
        result
    }

    /// Creates and stores a proposal that sends all shielded funds of
    /// `account_id` to `address`, under the same pause as
    /// [`Self::propose_send`], which the caller settles the same way. To
    /// show the fee and amount without proposing, use
    /// [`Self::preview_send_all_shielded_funds`].
    pub async fn propose_send_all_shielded_funds(
        &mut self,
        address: ZcashAddress,
        memo: Option<zcash_protocol::memo::MemoBytes>,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let minted = self.hold_proposal_pause();
        let result = {
            let mut wallet = self.wallet().write().await;
            wallet
                .create_sendall_shielded_proposal(address, memo, account_id)
                .inspect(|proposal| {
                    wallet.store_proposal(ZingoProposal::Send {
                        proposal: proposal.clone(),
                        sending_account: account_id,
                    });
                })
        };
        if result.is_err() && minted {
            self.release_proposal_pause(true);
        }
        result
    }

    /// Creates and stores a proposal for shielding all transparent funds,
    /// under the same stored-proposal pause as [`Self::propose_send`],
    /// which the caller settles the same way. To show the shield fee
    /// without proposing, use [`Self::preview_shield`]. The shield path
    /// previously read spendable transparent outputs without pausing the engine at all.
    pub async fn propose_shield(
        &mut self,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeShieldProposal, ProposeShieldError> {
        let minted = self.hold_proposal_pause();
        let result = {
            let mut wallet = self.wallet().write().await;
            wallet
                .create_shield_proposal(account_id)
                .inspect(|proposal| {
                    wallet.store_proposal(ZingoProposal::Shield {
                        proposal: proposal.clone(),
                        shielding_account: account_id,
                    });
                })
        };
        if result.is_err() && minted {
            self.release_proposal_pause(true);
        }
        result
    }

    /// Creates and stores a proposal to send `amount` to the transparent
    /// address `recipient` with `data` in an OP_RETURN (null-data) output.
    /// `recipient` is a P2PKH, P2SH, or TEX address. Holds the same
    /// stored-proposal pause as [`Self::propose_send`], which the caller
    /// settles the same way.
    ///
    /// The ephemeral source address is derived, not reserved. The wallet
    /// reserves it in [`Self::send_stored_proposal`], when the deshield
    /// is built. A dropped proposal leaves no trace in the address book.
    /// See [`OpReturnProposal`] for the two transactions the proposal
    /// describes and the fees it reports.
    pub async fn propose_send_with_op_return(
        &mut self,
        recipient: ZcashAddress,
        amount: Zatoshis,
        data: OpReturnData,
        account_id: zip32::AccountId,
    ) -> Result<OpReturnProposal, LightClientError> {
        if let Some(deshield_txid) = self.wallet().read().await.pending_op_return_deshield() {
            return Err(SendError::OpReturnResumePending { deshield_txid }.into());
        }
        let minted = self.hold_proposal_pause();
        let result = self
            .create_op_return_proposal(recipient, amount, data, account_id)
            .await;
        match &result {
            Ok(proposal) => self
                .wallet()
                .write()
                .await
                .store_proposal(ZingoProposal::OpReturn(proposal.clone())),
            Err(_) if minted => self.release_proposal_pause(true),
            Err(_) => (),
        }
        result
    }

    /// Builds an [`OpReturnProposal`] without storing it. Derives the next
    /// ephemeral source address, sizes the OP_RETURN send fee, and creates
    /// the deshield proposal for `amount` plus that fee.
    pub(crate) async fn create_op_return_proposal(
        &mut self,
        recipient: ZcashAddress,
        amount: Zatoshis,
        data: OpReturnData,
        account_id: zip32::AccountId,
    ) -> Result<OpReturnProposal, LightClientError> {
        use zcash_protocol::consensus::Parameters as _;

        let mut wallet = self.wallet().write().await;
        let chain_type = wallet.chain_type();

        let (recipient, tex_recipients) = match recipient
            .convert_if_network::<zcash_keys::address::Address>(chain_type.network_type())
        {
            Ok(zcash_keys::address::Address::Transparent(address)) => (address, Vec::new()),
            Ok(zcash_keys::address::Address::Tex(hash)) => (
                zcash_transparent::address::TransparentAddress::PublicKeyHash(hash),
                vec![hash],
            ),
            _ => {
                return Err(
                    SendError::OpReturn(WalletError::OpReturnRecipientNotTransparent).into(),
                );
            }
        };

        let (source_address_id, source_address) = wallet
            .derive_refund_addresses(1, account_id)
            .map_err(|e| SendError::OpReturn(WalletError::from(e)))?
            .into_iter()
            .next()
            .expect("a request for one address yields one address");

        let target_height = wallet
            .get_migration_heights()
            .map_err(SendError::OpReturn)?
            .ok_or(SendError::OpReturn(WalletError::NoSyncData))?
            .0;

        let op_return_fee = wallet
            .op_return_send_fee(&recipient, &data, target_height)
            .map_err(SendError::OpReturn)?;

        let deshield_amount = (amount + op_return_fee).ok_or_else(|| {
            SendError::OpReturn(WalletError::TransparentBuild(
                "deshield amount overflows the zatoshi range".to_string(),
            ))
        })?;

        let source_zcash_address =
            zcash_keys::address::Address::Transparent(source_address).to_zcash_address(&chain_type);

        let deshield_request = transaction_request_from_receivers(vec![Receiver::new(
            source_zcash_address,
            deshield_amount,
            None,
        )])
        .map_err(|e| {
            SendError::OpReturn(WalletError::TransparentBuild(format!(
                "deshield request: {e}"
            )))
        })?;

        let deshield = wallet
            .create_send_proposal_for_tex(deshield_request, account_id, tex_recipients)
            .map_err(SendError::ProposeSendError)?;

        OpReturnProposal::new(
            deshield,
            account_id,
            source_address_id,
            source_address,
            recipient,
            amount,
            data,
            op_return_fee,
        )
        .map_err(|refusal| SendError::ProposeSendError(refusal).into())
    }

    /// Creates the proposal [`Self::propose_send`] would store, without
    /// storing it or pausing sync: a display-only read of its fee and
    /// pools for a consumer whose user is still deciding. The proposal
    /// cannot be sent; to send, call `propose_send` with the same request
    /// and settle it (see the module docs). The errors are those of
    /// `propose_send`: a wallet that cannot cover the request returns
    /// `InsufficientFunds`, one that still needs a scan `ScanRequired`.
    pub async fn preview_send(
        &self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        self.preview(|wallet| wallet.create_send_proposal(request, account_id))
            .await
    }

    /// Creates the proposal [`Self::propose_send_all_shielded_funds`] would store, without
    /// storing it or pausing sync, the preview of a send-all: its fee, the
    /// amount the recipient receives and its pools.
    pub async fn preview_send_all_shielded_funds(
        &self,
        address: ZcashAddress,
        memo: Option<zcash_protocol::memo::MemoBytes>,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        self.preview(|wallet| wallet.create_sendall_shielded_proposal(address, memo, account_id))
            .await
    }

    /// Creates the proposal [`Self::propose_shield`] would store, without
    /// storing it or pausing sync, the preview of a shield: its fee and
    /// the value it shields. The errors are those of `propose_shield`.
    pub async fn preview_shield(
        &self,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeShieldProposal, ProposeShieldError> {
        self.preview(|wallet| wallet.create_shield_proposal(account_id))
            .await
    }

    /// Runs one proposal creation against the wallet and returns what it
    /// made, storing nothing. Creation takes the wallet write lock, as the
    /// input selection traits are `&mut`, and holds it only for the call.
    async fn preview<T, E>(
        &self,
        create: impl FnOnce(&mut crate::wallet::LightWallet) -> Result<T, E>,
    ) -> Result<T, E> {
        create(&mut *self.wallet().write().await)
    }

    /// Returns the maximum value that can be sent from `account_id` to
    /// `address`: the shielded spendable balance less the fee. A wallet
    /// that cannot cover the fee reports zero. A wallet that still needs
    /// a scan returns the `ScanRequired` error. To send that amount, use
    /// [`Self::propose_send_all_shielded_funds`] rather than a `propose_send` request.
    /// Stores nothing and pauses nothing.
    pub async fn max_send_value(
        &self,
        address: ZcashAddress,
        account_id: zip32::AccountId,
    ) -> Result<Zatoshis, ProposeSendError> {
        match self
            .preview_send_all_shielded_funds(address, None, account_id)
            .await
        {
            Ok(proposal) => Ok(recipient_amount(&proposal)),
            Err(ProposeSendError::TransparentDust { .. }) => Ok(Zatoshis::ZERO),
            Err(ProposeSendError::Proposal(refusal))
                if matches!(
                    *refusal,
                    ProposalError::InsufficientFunds { .. }
                        | ProposalError::Proposal(StepError::PqPaymentBelowDustThreshold { .. })
                ) =>
            {
                Ok(Zatoshis::ZERO)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn minimum_payment_value(&self, address: &Address) -> Option<Zatoshis> {
        self.wallet().read().await.minimum_payment_value(address)
    }
}

#[cfg(test)]
mod shielding {
    use crate::testutils::test_vectors::seeds;

    use crate::{
        config::{ClientConfig, WalletConfig},
        lightclient::LightClient,
        testutils::default_test_wallet_settings,
        wallet::error::ProposeShieldError,
    };

    async fn create_basic_client() -> LightClient {
        let config = ClientConfig::builder()
            .set_wallet_config(WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seeds::HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419200,
                wallet_settings: default_test_wallet_settings(),
            })
            .build()
            .unwrap();
        LightClient::new(config, true).await.unwrap()
    }

    #[tokio::test]
    async fn propose_shield_missing_scan_prerequisite() {
        let basic_client = create_basic_client().await;
        let propose_shield_result = basic_client
            .wallet()
            .write()
            .await
            .create_shield_proposal(zip32::AccountId::ZERO);
        match propose_shield_result {
            Err(ProposeShieldError::Component(refusal))
                if matches!(
                    *refusal,
                    zcash_client_backend::data_api::error::Error::ScanRequired
                ) =>
            {
                true
            }
            _ => panic!("Unexpected error state!"),
        };
    }
    #[tokio::test]
    async fn get_transparent_addresses() {
        let basic_client = create_basic_client().await;
        let transparent_addresses: Vec<_> = basic_client
            .wallet()
            .read()
            .await
            .transparent_addresses()
            .values()
            .copied()
            .collect();

        assert_eq!(
            transparent_addresses,
            [
                zcash_transparent::address::TransparentAddress::PublicKeyHash([
                    161, 138, 222, 242, 254, 121, 71, 105, 93, 131, 177, 31, 59, 185, 120, 148,
                    255, 189, 198, 33
                ])
            ]
        );
    }
}

/// Migrated from libtonode's `send_all` suite: these guarantees are pure
/// proposal logic over wallet state, so a synthetic wallet replaces the
/// LocalNet round trip.
#[cfg(test)]
mod send_all {
    use zcash_protocol::PoolType;
    use zcash_protocol::value::Zatoshis;

    use crate::lightclient::LightClient;
    use crate::testutils::lightclient::from_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::error::ProposeSendError;
    use crate::wallet::keys::unified::ReceiverSelection;

    use zcash_address::ZcashAddress;
    /// Migrated from libtonode `send_all::ptfm_insufficient_funds`: a
    /// send-all whose only note cannot cover the fee of a cross-pool spend
    /// reports the fee plus one as the required amount.
    #[tokio::test]
    async fn ptfm_insufficient_funds() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(10_000)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal_error = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::SAPLING),
                None,
                zip32::AccountId::ZERO,
            )
            .await;

        let Err(ProposeSendError::Proposal(refusal)) = proposal_error else {
            panic!("expected a refused proposal")
        };
        let zcash_client_backend::data_api::error::Error::InsufficientFunds {
            available,
            required,
        } = *refusal
        else {
            panic!("expected an InsufficientFunds error")
        };
        assert_eq!(available, Zatoshis::const_from_u64(10_000));
        assert_eq!(required, Zatoshis::const_from_u64(20_001));
    }

    /// Migrated from libtonode `send_all::ptfm_zero_value`: a send-all
    /// whose only note is entirely consumed by the fee is rejected as
    /// insufficient funds. The 20_000-zat note exactly covers the V6 fee
    /// (orchard input bundle plus ironwood payment bundle, two padded
    /// actions each), leaving zero to send.
    #[tokio::test]
    async fn ptfm_zero_value() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(20_000)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal_error = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
                None,
                zip32::AccountId::ZERO,
            )
            .await;

        let Err(ProposeSendError::Proposal(refusal)) = proposal_error else {
            panic!("expected a refused proposal")
        };
        let zcash_client_backend::data_api::error::Error::InsufficientFunds {
            available,
            required,
        } = *refusal
        else {
            panic!("expected an InsufficientFunds error")
        };
        assert_eq!(available, Zatoshis::const_from_u64(20_000));
        assert_eq!(required, Zatoshis::const_from_u64(20_001));
    }

    /// Migrated from libtonode `send_all::ptfm_general`: a send-all from a
    /// wallet fragmented across both shielded pools drains every non-dust
    /// note and leaves the dust behind. The original assembled the
    /// fragmentation with five LocalNet sends and asserted zero
    /// balances-excluding-dust after mining, which is this same contract,
    /// one mined round trip later: send-all pays out the dust-excluded
    /// spendable balance minus the fee, so notes at or below the 5_000-zat
    /// `MARGINAL_FEE` dust line (which net nothing after paying for their
    /// own input) are never selected.
    #[tokio::test]
    async fn ptfm_general() {
        let viable_values = [100_000u64, 50_000];
        let orchard_values = [100_000, 5_000, 4_000];
        let sapling_values = [50_000, 4_000];

        let mut builder = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        );
        for value in orchard_values {
            builder = builder.orchard_note(value);
        }
        for value in sapling_values {
            builder = builder.sapling_note(value);
        }
        let mut client = LightClient::new_for_test(builder.build()).await;

        let proposal = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::SAPLING),
                None,
                zip32::AccountId::ZERO,
            )
            .await
            .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let mut selected: Vec<u64> = step
            .shielded_inputs()
            .expect("a shielded-funds send-all selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        selected.sort_unstable();
        assert_eq!(
            selected,
            [50_000, 100_000],
            "send-all selects exactly the non-dust notes of both pools"
        );
        let fee = u64::from(step.balance().fee_required());
        let payment: u64 = step
            .transaction_request()
            .payments()
            .values()
            .map(|payment| u64::from(payment.amount().expect("send-all payments carry amounts")))
            .sum();
        assert_eq!(payment + fee, viable_values.iter().sum::<u64>());
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change, 0, "send-all leaves no non-dust value behind");
    }

    /// Migrated from libtonode `fast::send_not_fully_synced` (renamed: no
    /// sync exists offline). The original proposed a send-all to the
    /// wallet's own sapling address while the validator ran five blocks
    /// ahead, asserting only that propose-and-send succeeded. Proposing
    /// never consults the server, so the offline half is exactly this
    /// self-destination send-all. The behind-tip send half remains covered
    /// by `load_wallet::verify_old_wallet_uses_server_height_in_send`.
    #[tokio::test]
    async fn send_all_to_own_sapling_proposes() {
        let note_value = 100_000;
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(note_value)
        .build();
        let (_, own_sapling) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let destination =
            ZcashAddress::try_from_encoded(&own_sapling.encode(&wallet.chain_type())).unwrap();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal = client
            .propose_send_all_shielded_funds(destination, None, zip32::AccountId::ZERO)
            .await
            .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let fee = u64::from(step.balance().fee_required());
        let payment: u64 = step
            .transaction_request()
            .payments()
            .values()
            .map(|payment| u64::from(payment.amount().expect("send-all payments carry amounts")))
            .sum();
        assert_eq!(payment + fee, note_value);
    }

    #[tokio::test]
    async fn send_all_to_transparent_recipient() {
        let mut client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .orchard_note(100_000)
            .orchard_note(50_000)
            .build(),
        )
        .await;

        let proposal = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::Transparent),
                None,
                zip32::AccountId::ZERO,
            )
            .await
            .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let fee = u64::from(step.balance().fee_required());
        let payment: u64 = step
            .transaction_request()
            .payments()
            .values()
            .map(|payment| u64::from(payment.amount().unwrap()))
            .sum();
        assert_eq!(payment + fee, 150_000);
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change, 0, "send-all leaves no non-dust value behind");
    }

    #[tokio::test]
    async fn max_send_value_is_zero_for_an_empty_wallet() {
        let client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .build(),
        )
        .await;

        for address in [
            synthetic_wallet::external_zcash_address(PoolType::Transparent),
            synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
        ] {
            assert_eq!(
                client
                    .max_send_value(address, zip32::AccountId::ZERO)
                    .await
                    .unwrap(),
                Zatoshis::ZERO
            );
        }
    }

    #[tokio::test]
    async fn max_send_value_requires_a_scan_on_an_unsynced_wallet() {
        let config = crate::config::ClientConfig::builder()
            .set_wallet_config(crate::config::WalletConfig::MnemonicPhrase {
                mnemonic_phrase: crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED
                    .to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419200,
                wallet_settings: crate::testutils::default_test_wallet_settings(),
            })
            .build()
            .unwrap();
        let client = LightClient::new(config, true).await.unwrap();

        assert!(matches!(
            client
                .max_send_value(
                    synthetic_wallet::external_zcash_address(PoolType::Transparent),
                    zip32::AccountId::ZERO
                )
                .await,
            Err(ProposeSendError::Proposal(refusal)) if matches!(*refusal, zcash_client_backend::data_api::error::Error::ScanRequired)
        ));
    }

    #[tokio::test]
    async fn max_send_value_is_zero_when_fee_consumes_everything() {
        let client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .orchard_note(20_000)
            .build(),
        )
        .await;

        assert_eq!(
            client
                .max_send_value(
                    synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
                    zip32::AccountId::ZERO
                )
                .await
                .unwrap(),
            Zatoshis::ZERO
        );
    }

    const NOTES_BEYOND_ONE_TRANSACTION: u32 = 150;

    async fn client_with_more_notes_than_one_transaction_spends() -> LightClient {
        let mut client = LightClient::new_for_test(synthetic_wallet::fragmented_orchard_wallet(
            NOTES_BEYOND_ONE_TRANSACTION,
        ))
        .await;
        let one_note_payment = from_inputs::propose(
            &mut client,
            vec![(
                synthetic_wallet::external_address(PoolType::IRONWOOD).as_str(),
                synthetic_wallet::FRAGMENTED_NOTE_VALUE,
                None,
            )],
        )
        .await;
        assert!(
            one_note_payment.is_ok(),
            "the wallet can send a small amount: {one_note_payment:?}"
        );
        client
    }

    #[tokio::test]
    async fn send_all_proposes_for_a_wallet_with_more_notes_than_one_transaction_spends() {
        let client = client_with_more_notes_than_one_transaction_spends().await;

        let send_all = client
            .wallet()
            .write()
            .await
            .create_sendall_shielded_proposal(
                synthetic_wallet::external_zcash_address(PoolType::IRONWOOD),
                None,
                zip32::AccountId::ZERO,
            );

        assert!(send_all.is_ok(), "{send_all:?}");
    }

    #[tokio::test]
    async fn max_send_value_is_an_amount_for_a_wallet_with_more_notes_than_one_transaction_spends()
    {
        let client = client_with_more_notes_than_one_transaction_spends().await;

        let max = client
            .max_send_value(
                synthetic_wallet::external_zcash_address(PoolType::IRONWOOD),
                zip32::AccountId::ZERO,
            )
            .await;

        assert!(
            matches!(max, Ok(amount) if amount > Zatoshis::ZERO),
            "{max:?}"
        );
    }

    #[tokio::test]
    async fn send_all_rejects_a_memo_to_a_transparent_recipient() {
        let mut client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .orchard_note(100_000)
            .build(),
        )
        .await;
        let memo = zcash_protocol::memo::MemoBytes::from_bytes(b"memo").unwrap();

        let proposal_error = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::Transparent),
                Some(memo),
                zip32::AccountId::ZERO,
            )
            .await;
        assert!(matches!(
            proposal_error,
            Err(ProposeSendError::Proposal(refusal)) if matches!(*refusal, zcash_client_backend::data_api::error::Error::Payment( zcash_client_backend::zip321::PaymentError::TransparentMemo ))
        ));
    }

    #[tokio::test]
    async fn send_all_on_an_unsynced_wallet_requires_a_scan() {
        let config = crate::config::ClientConfig::builder()
            .set_wallet_config(crate::config::WalletConfig::MnemonicPhrase {
                mnemonic_phrase: crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED
                    .to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419200,
                wallet_settings: crate::testutils::default_test_wallet_settings(),
            })
            .build()
            .unwrap();
        let mut client = LightClient::new(config, true).await.unwrap();

        let proposal_error = client
            .propose_send_all_shielded_funds(
                synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
                None,
                zip32::AccountId::ZERO,
            )
            .await;
        assert!(matches!(
            proposal_error,
            Err(ProposeSendError::Proposal(refusal)) if matches!(*refusal, zcash_client_backend::data_api::error::Error::ScanRequired)
        ));
    }

    fn external_tex_address() -> zcash_address::ZcashAddress {
        zcash_address::ZcashAddress::try_from_encoded(&synthetic_wallet::external_tex_address())
            .expect("a TEX address the stranger wallet just encoded parses")
    }

    /// Pins the zero-valued change note the send path always writes,
    /// which the send-max sizing does not price. With two legacy Orchard
    /// notes a post-NU6.3 orchard_v3 bundle costs spends + outputs rather
    /// than max(spends, outputs), so that change output is worth one more
    /// logical action, and the reported max must still send to a TEX
    /// recipient.
    #[tokio::test]
    async fn max_send_value_to_tex_with_legacy_orchard_notes_is_sendable() {
        let mut client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .orchard_note(100_000)
            .orchard_note(50_000)
            .build(),
        )
        .await;
        let destination = external_tex_address();

        let max = client
            .max_send_value(destination.clone(), zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert!(
            max > Zatoshis::ZERO,
            "two legacy orchard notes must report a sendable max to a TEX address"
        );

        let request = zcash_client_backend::zip321::TransactionRequest::new(vec![
            zcash_client_backend::zip321::Payment::without_memo(destination.clone(), max),
        ])
        .unwrap();
        client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .expect("the reported max must actually propose");

        let past_max = (max + Zatoshis::const_from_u64(1)).unwrap();
        let past_request = zcash_client_backend::zip321::TransactionRequest::new(vec![
            zcash_client_backend::zip321::Payment::without_memo(destination, past_max),
        ])
        .unwrap();
        assert!(matches!(
            client
                .propose_send(past_request, zip32::AccountId::ZERO)
                .await,
            Err(ProposeSendError::Proposal(refusal)) if matches!(*refusal, zcash_client_backend::data_api::error::Error::InsufficientFunds { .. })
        ));
    }

    /// Pins the same unpriced change output against a shielded
    /// destination, where the two legacy Orchard notes still make it cost
    /// an extra action but the send carries no padded transparent leg.
    #[tokio::test]
    async fn max_send_value_to_shielded_with_legacy_orchard_notes_is_sendable() {
        let mut client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .orchard_note(100_000)
            .orchard_note(50_000)
            .build(),
        )
        .await;
        let destination = synthetic_wallet::external_zcash_address(PoolType::ORCHARD);

        let max = client
            .max_send_value(destination.clone(), zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert!(
            max > Zatoshis::ZERO,
            "two legacy orchard notes must report a sendable max to a shielded address"
        );

        let request = zcash_client_backend::zip321::TransactionRequest::new(vec![
            zcash_client_backend::zip321::Payment::without_memo(destination.clone(), max),
        ])
        .unwrap();
        client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .expect("the reported max must actually propose");

        let past_max = (max + Zatoshis::const_from_u64(1)).unwrap();
        let past_request = zcash_client_backend::zip321::TransactionRequest::new(vec![
            zcash_client_backend::zip321::Payment::without_memo(destination, past_max),
        ])
        .unwrap();
        assert!(matches!(
            client
                .propose_send(past_request, zip32::AccountId::ZERO)
                .await,
            Err(ProposeSendError::Proposal(refusal)) if matches!(*refusal, zcash_client_backend::data_api::error::Error::InsufficientFunds { .. })
        ));
    }

    /// The selector refuses 80_000 from the Ironwood note alone.
    #[tokio::test]
    async fn send_all_to_tex_falls_back_when_the_selector_refuses_the_sized_amount() {
        let mut client = LightClient::new_for_test(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .ironwood_note(100_000)
            .sapling_note(15_000)
            .build(),
        )
        .await;
        let destination = external_tex_address();

        let proposal = client
            .propose_send_all_shielded_funds(destination.clone(), None, zip32::AccountId::ZERO)
            .await
            .expect("the send-max proposal stands in for the refused request");
        let fee: u64 = proposal
            .steps()
            .iter()
            .map(|step| step.balance().fee_required().into_u64())
            .sum();
        assert_eq!(
            crate::wallet::propose::recipient_amount(&proposal),
            Zatoshis::const_from_u64(80_000)
        );
        assert_eq!(fee, 35_000);

        assert_eq!(
            client
                .max_send_value(destination, zip32::AccountId::ZERO)
                .await
                .unwrap(),
            Zatoshis::const_from_u64(80_000)
        );
    }
}

/// Migrated from the libtonode chain_generics simpool instantiations
/// (`simpool_insufficient_{1,10_000}_{orchard,sapling}_to_*` and
/// `simpool_no_fund_1_000_000_to_*`): the insufficient-funds and unfunded
/// propose errors are pure proposal logic over wallet state, so a synthetic
/// wallet replaces the LocalNet environment and its multi-hop funding
/// chain.
#[cfg(test)]
mod simpool {
    use zcash_protocol::{PoolType, ShieldedPool};

    use crate::lightclient::LightClient;
    use crate::testutils::fee_tables;
    use crate::testutils::lightclient::from_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};

    /// A wallet holding one `source`-pool note `underflow_amount` short of
    /// a 100_000 send to `pool` reports the exact shortfall.
    async fn insufficient(source: ShieldedPool, underflow_amount: u64, pool: PoolType) {
        let expected_fee = fee_tables::one_to_one(Some(source), pool, true);
        let secondary_fund = 100_000 + expected_fee - underflow_amount;
        let builder = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        );
        let wallet = match source {
            ShieldedPool::Ironwood => builder.ironwood_note(secondary_fund),
            ShieldedPool::Orchard => builder.orchard_note(secondary_fund),
            ShieldedPool::Sapling => builder.sapling_note(secondary_fund),
        }
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let tertiary_fund = 100_000;
        assert_eq!(
            from_inputs::propose(
                &mut client,
                vec![(
                    synthetic_wallet::external_address(pool).as_str(),
                    tertiary_fund,
                    None
                )],
            )
            .await
            .unwrap_err()
            .to_string(),
            format!(
                "Insufficient balance (have {}, need {} including fee)",
                secondary_fund,
                tertiary_fund + expected_fee
            )
        );
    }

    /// A wallet with no funds at all reports the full amount-plus-fee need.
    async fn unfunded_to(try_amount: u64, pool: PoolType) {
        let expected_fee = fee_tables::one_to_one(None, pool, true);
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        assert_eq!(
            from_inputs::propose(
                &mut client,
                vec![(
                    synthetic_wallet::external_address(pool).as_str(),
                    try_amount,
                    None
                )],
            )
            .await
            .unwrap_err()
            .to_string(),
            format!(
                "Insufficient balance (have {}, need {} including fee)",
                0,
                try_amount + expected_fee
            )
        );
    }

    #[tokio::test]
    async fn insufficient_1_ironwood_to_ironwood() {
        insufficient(ShieldedPool::Ironwood, 1, PoolType::IRONWOOD).await;
    }
    #[tokio::test]
    async fn insufficient_1_ironwood_to_sapling() {
        insufficient(ShieldedPool::Ironwood, 1, PoolType::SAPLING).await;
    }
    #[tokio::test]
    async fn insufficient_1_ironwood_to_transparent() {
        insufficient(ShieldedPool::Ironwood, 1, PoolType::Transparent).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_ironwood_to_ironwood() {
        insufficient(ShieldedPool::Ironwood, 10_000, PoolType::IRONWOOD).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_ironwood_to_sapling() {
        insufficient(ShieldedPool::Ironwood, 10_000, PoolType::SAPLING).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_ironwood_to_transparent() {
        insufficient(ShieldedPool::Ironwood, 10_000, PoolType::Transparent).await;
    }
    #[tokio::test]
    async fn no_fund_1_000_000_to_ironwood() {
        unfunded_to(1_000_000, PoolType::IRONWOOD).await;
    }
    #[tokio::test]
    async fn no_fund_1_000_000_to_sapling() {
        unfunded_to(1_000_000, PoolType::SAPLING).await;
    }
    #[tokio::test]
    async fn no_fund_1_000_000_to_transparent() {
        unfunded_to(1_000_000, PoolType::Transparent).await;
    }
    #[tokio::test]
    async fn insufficient_1_sapling_to_ironwood() {
        insufficient(ShieldedPool::Sapling, 1, PoolType::IRONWOOD).await;
    }
    #[tokio::test]
    async fn insufficient_1_sapling_to_sapling() {
        insufficient(ShieldedPool::Sapling, 1, PoolType::SAPLING).await;
    }
    #[tokio::test]
    async fn insufficient_1_sapling_to_transparent() {
        insufficient(ShieldedPool::Sapling, 1, PoolType::Transparent).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_sapling_to_ironwood() {
        insufficient(ShieldedPool::Sapling, 10_000, PoolType::IRONWOOD).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_sapling_to_sapling() {
        insufficient(ShieldedPool::Sapling, 10_000, PoolType::SAPLING).await;
    }
    #[tokio::test]
    async fn insufficient_10_000_sapling_to_transparent() {
        insufficient(ShieldedPool::Sapling, 10_000, PoolType::Transparent).await;
    }
}

/// Migrated from the libtonode chain_generics pool matrix: every shielded
/// source paired with every receiver pool, with and without change, plus
/// the transparent minimum-value and boundary-value rows. The matrix's
/// fee, value, and change assertions are pure proposer arithmetic, so a
/// synthetic wallet funded with exactly `value + change + fee` replaces
/// the LocalNet environment and its two-hop funding chain. Each case
/// asserts the proposal pays `value`, charges the `fee_tables::one_to_one`
/// fee, and returns exactly `change`. The Transmitted-to-Confirmed round
/// trip the matrix also exercised remains covered by the two surviving
/// chain_generics fixtures, which drive the same follow_proposal machinery
/// (with test_mempool off, so the Mempool-status leg is not asserted
/// there).
#[cfg(test)]
mod pool_matrix {
    use zcash_protocol::{PoolType, ShieldedPool};

    use crate::lightclient::LightClient;
    use crate::testutils::fee_tables;
    use crate::testutils::lightclient::from_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};

    /// One matrix cell: a wallet holding a single `source` note of exactly
    /// `receiver_value + change + fee` proposes a `receiver_value` send to
    /// a `pool` destination, and the proposal's fee and change land on the
    /// fee table's prediction to the zatoshi.
    async fn matrix_case(source: ShieldedPool, pool: PoolType, receiver_value: u64, change: u64) {
        let expected_fee = fee_tables::one_to_one(Some(source), pool, change > 0);
        let funding = receiver_value + change + expected_fee;
        let builder = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        );
        let wallet = match source {
            ShieldedPool::Ironwood => builder.ironwood_note(funding),
            ShieldedPool::Orchard => builder.orchard_note(funding),
            ShieldedPool::Sapling => builder.sapling_note(funding),
        }
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination = synthetic_wallet::external_address(pool);
        let proposal = from_inputs::propose(
            &mut client,
            vec![(destination.as_str(), receiver_value, None)],
        )
        .await
        .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        assert_eq!(u64::from(step.balance().fee_required()), expected_fee);
        let proposed_change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(proposed_change, change);
        let payment: u64 = step
            .transaction_request()
            .payments()
            .values()
            .map(|payment| u64::from(payment.amount().expect("matrix payments carry amounts")))
            .sum();
        assert_eq!(payment, receiver_value);
    }

    macro_rules! pool_matrix_case {
        ($name:ident, $source:expr, $receiver:expr, $send_value:expr, $change:expr) => {
            #[tokio::test]
            async fn $name() {
                matrix_case($source, $receiver, $send_value, $change).await;
            }
        };
    }

    pool_matrix_case!(
        sapling_sends_to_transparent,
        ShieldedPool::Sapling,
        PoolType::TRANSPARENT,
        10_000,
        1_000
    );
    pool_matrix_case!(
        sapling_sends_to_sapling,
        ShieldedPool::Sapling,
        PoolType::SAPLING,
        10_000,
        1_000
    );
    pool_matrix_case!(
        sapling_sends_to_ironwood,
        ShieldedPool::Sapling,
        PoolType::IRONWOOD,
        10_000,
        1_000
    );
    pool_matrix_case!(
        ironwood_sends_to_transparent,
        ShieldedPool::Ironwood,
        PoolType::TRANSPARENT,
        10_000,
        1_000
    );
    pool_matrix_case!(
        ironwood_sends_to_sapling,
        ShieldedPool::Ironwood,
        PoolType::SAPLING,
        10_000,
        1_000
    );
    pool_matrix_case!(
        ironwood_sends_to_ironwood,
        ShieldedPool::Ironwood,
        PoolType::IRONWOOD,
        10_000,
        1_000
    );
    pool_matrix_case!(
        sapling_sends_to_transparent_no_change,
        ShieldedPool::Sapling,
        PoolType::TRANSPARENT,
        10_000,
        0
    );
    pool_matrix_case!(
        sapling_sends_to_sapling_no_change,
        ShieldedPool::Sapling,
        PoolType::SAPLING,
        10_000,
        0
    );
    pool_matrix_case!(
        sapling_sends_to_ironwood_no_change,
        ShieldedPool::Sapling,
        PoolType::IRONWOOD,
        10_000,
        0
    );
    pool_matrix_case!(
        orchard_sends_to_transparent_no_change,
        ShieldedPool::Orchard,
        PoolType::TRANSPARENT,
        10_000,
        0
    );
    pool_matrix_case!(
        orchard_sends_to_sapling_no_change,
        ShieldedPool::Orchard,
        PoolType::SAPLING,
        10_000,
        0
    );
    pool_matrix_case!(
        orchard_sends_to_orchard_no_change,
        ShieldedPool::Orchard,
        PoolType::ORCHARD,
        10_000,
        0
    );
    pool_matrix_case!(
        orchard_sends_to_ironwood_no_change,
        ShieldedPool::Orchard,
        PoolType::IRONWOOD,
        10_000,
        0
    );
    pool_matrix_case!(
        ironwood_sends_to_transparent_no_change,
        ShieldedPool::Ironwood,
        PoolType::TRANSPARENT,
        10_000,
        0
    );
    pool_matrix_case!(
        ironwood_sends_to_sapling_no_change,
        ShieldedPool::Ironwood,
        PoolType::SAPLING,
        10_000,
        0
    );
    pool_matrix_case!(
        ironwood_sends_to_ironwood_no_change,
        ShieldedPool::Ironwood,
        PoolType::IRONWOOD,
        10_000,
        0
    );
    pool_matrix_case!(
        sapling_sends_to_orchard,
        ShieldedPool::Sapling,
        PoolType::ORCHARD,
        10_000,
        1_000
    );
    pool_matrix_case!(
        sapling_sends_to_orchard_no_change,
        ShieldedPool::Sapling,
        PoolType::ORCHARD,
        10_000,
        0
    );
    pool_matrix_case!(
        ironwood_sends_to_orchard,
        ShieldedPool::Ironwood,
        PoolType::ORCHARD,
        10_000,
        1_000
    );
    pool_matrix_case!(
        ironwood_sends_to_orchard_no_change,
        ShieldedPool::Ironwood,
        PoolType::ORCHARD,
        10_000,
        0
    );
    pool_matrix_case!(
        orchard_sends_to_transparent,
        ShieldedPool::Orchard,
        PoolType::TRANSPARENT,
        10_000,
        1_000
    );
    pool_matrix_case!(
        orchard_sends_to_sapling,
        ShieldedPool::Orchard,
        PoolType::SAPLING,
        10_000,
        1_000
    );
    pool_matrix_case!(
        orchard_sends_to_orchard,
        ShieldedPool::Orchard,
        PoolType::ORCHARD,
        10_000,
        1_000
    );
    pool_matrix_case!(
        orchard_sends_to_ironwood,
        ShieldedPool::Orchard,
        PoolType::IRONWOOD,
        10_000,
        1_000
    );
    // 546 zatoshis is the canonical transparent dust threshold. The
    // proposer permits it; whether a relay accepts it is the network's
    // business, and zebra's mempool dust rule was the reason this row's
    // LocalNet ancestor sent 546 rather than 1.
    pool_matrix_case!(
        sapling_sends_to_transparent_minimum_value,
        ShieldedPool::Sapling,
        PoolType::TRANSPARENT,
        546,
        0
    );
    pool_matrix_case!(
        sapling_sends_to_transparent_boundary_values,
        ShieldedPool::Sapling,
        PoolType::TRANSPARENT,
        49_999,
        9_999
    );
}

/// Offline proposal-shape tests over synthetic wallets: shield proposals
/// and note-selection behavior, migrated from LocalNet tests whose
/// assertions were all propose-stage.
#[cfg(test)]
mod proposal_shape {
    use zcash_protocol::{PoolType, ShieldedPool};

    use crate::data::proposal::ProportionalFeeProposal;
    use crate::lightclient::LightClient;
    use crate::testutils::fee_tables;
    use crate::testutils::lightclient::from_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::LightWallet;

    /// A pool whose spendable list is exhausted mid-selection must still
    /// report the value it covered. The regression this pins: selecting the
    /// pool's last candidate note broke out of the selection loop before
    /// the remaining-needed figure was recomputed, so the caller saw a
    /// stale positive remainder and the next pool selected against a
    /// target that was already met. The wallet holds the covering note in
    /// Orchard and a larger note in Sapling (the two trailing pools of
    /// the selector's preference order for an Ironwood payment), so the
    /// assertion is independent of that order's head.
    #[tokio::test]
    async fn exhausted_pool_does_not_over_select() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(50_000)
        .sapling_note(100_000)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination =
            synthetic_wallet::external_address(PoolType::Shielded(ShieldedPool::Ironwood));
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), 20_000, None)])
                .await
                .unwrap();
        let selected: Vec<u64> = proposal
            .steps()
            .first()
            .shielded_inputs()
            .expect("a shielded send selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        assert_eq!(
            selected,
            [50_000],
            "one note covers the send; an emptied pool must not spill selection into the next"
        );
    }

    fn reserve_orchard_note(wallet: &mut LightWallet, value: u64) {
        use pepper_sync::wallet::{NoteInterface as _, OrchardNote, OutputInterface as _};

        use crate::wallet::migration::{
            BoundNote, ConsentBinding, MigrationParams, MigrationPhase, MigrationState, PartId,
            PartRecord, SigningStrategy,
        };

        let (output_id, nullifier) = wallet
            .wallet_transactions
            .values()
            .flat_map(OrchardNote::transaction_outputs)
            .find(|note| note.value() == value)
            .map(|note| {
                (
                    note.output_id(),
                    note.nullifier()
                        .expect("scanned notes carry nullifiers")
                        .to_bytes(),
                )
            })
            .expect("the caller names the value of a note the wallet holds");

        let params = MigrationParams::provisional(wallet.chain_type());
        wallet.migration = Some(MigrationState {
            consent: ConsentBinding {
                params_hash: params.params_hash(),
                plan_hash: [0; 32],
                consented_at: 0,
            },
            params,
            strategy: SigningStrategy::LazyAtBoundary,
            mode: crate::wallet::migration::MigrationMode::Scheduled,
            account: zip32::AccountId::ZERO,
            phase: MigrationPhase::PartsScheduled,
            parts: vec![PartRecord::new(
                PartId(0),
                value,
                BoundNote {
                    output_id,
                    nullifier,
                    commitment: [0; 32],
                },
            )],
        });
    }

    pub(super) fn first_step_note_values(proposal: &ProportionalFeeProposal) -> Vec<u64> {
        proposal
            .steps()
            .first()
            .shielded_inputs()
            .expect("a shielded send selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect()
    }

    /// A note bound to a pending migration part is withheld from ordinary
    /// input selection while a free note can satisfy the request (the
    /// ZIP 318 soft reservation). This is the unit-level twin of the
    /// libtonode `bound_note_reservation_and_external_spend_invalidation`
    /// scenario, and it fails alongside the exhausted-pool regression
    /// above: a stale remainder made the never-block fallback consume the
    /// bound note although the free note had already covered the target.
    #[tokio::test]
    async fn reservation_withholds_bound_note_while_a_free_note_suffices() {
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(100_000)
        .orchard_note(50_000)
        .build();

        reserve_orchard_note(&mut wallet, 100_000);
        let mut client = LightClient::new_for_test(wallet).await;

        let destination =
            synthetic_wallet::external_address(PoolType::Shielded(ShieldedPool::Ironwood));
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), 20_000, None)])
                .await
                .unwrap();
        let selected: Vec<u64> = proposal
            .steps()
            .first()
            .shielded_inputs()
            .expect("a shielded send selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        assert_eq!(
            selected,
            [50_000],
            "the free note covers the send; the bound note stays reserved"
        );
    }

    /// Migrated from libtonode `slow::dust_sends_change_correctly`: a send
    /// of less than the fee still proposes, since the fee comes out of the
    /// selected note and the remainder returns as change. The original
    /// asserted nothing beyond the send call succeeding. The offline
    /// proposal now asserts the shape the name always promised.
    #[tokio::test]
    async fn dust_sends_change_correctly() {
        let note_value = 100_000;
        let sent_value = 1_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(note_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination = synthetic_wallet::external_address(PoolType::IRONWOOD);
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), sent_value, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let fee = u64::from(step.balance().fee_required());
        assert_eq!(
            fee,
            fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::IRONWOOD, true)
        );
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change, note_value - sent_value - fee);
    }

    /// Offline twin of libtonode
    /// `basic_transactions::send_and_sync_with_multiple_notes_no_panic`,
    /// which stays live as the pipeline control: a 50_000 payment from
    /// two 40_000 notes must gather both (either alone is consumed by
    /// the payment plus the 10_000 one-to-one fee) and return exactly
    /// 20_000 change.
    #[tokio::test]
    async fn payment_no_single_note_covers_gathers_both_and_changes() {
        let note_value = 40_000;
        let sent_value = 50_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(note_value)
        .ironwood_note(note_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination = synthetic_wallet::external_address(PoolType::IRONWOOD);
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), sent_value, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let selected: Vec<u64> = step
            .shielded_inputs()
            .expect("a shielded payment selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        assert_eq!(selected, [note_value, note_value], "both notes gathered");
        let fee = u64::from(step.balance().fee_required());
        assert_eq!(
            fee,
            fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::IRONWOOD, true)
        );
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change, 2 * note_value - sent_value - fee);
        assert_eq!(change, 20_000);
    }

    /// Offline twin of libtonode `slow::sapling_dust_fee_collection`,
    /// which stays live as the pipeline control: from 100_000 orchard
    /// plus a 1_000-zat sapling dust note, a 50_000 send selects only
    /// the orchard note (dust cannot pay for its own input), charges the
    /// plain one-to-one fee, and leaves 40_000 change, the live test's
    /// closing balance, derived here at proposal time. The dust note
    /// stays behind untouched.
    #[tokio::test]
    async fn sapling_dust_is_not_collected_toward_fees() {
        let ironwood_value = 100_000;
        let sapling_dust = 1_000;
        let sent_value = 50_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(ironwood_value)
        .sapling_note(sapling_dust)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination = synthetic_wallet::external_address(PoolType::IRONWOOD);
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), sent_value, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let selected: Vec<u64> = step
            .shielded_inputs()
            .expect("a shielded payment selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        assert_eq!(selected, [ironwood_value], "the dust note is not selected");
        let fee = u64::from(step.balance().fee_required());
        assert_eq!(
            fee,
            fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::IRONWOOD, true)
        );
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change, ironwood_value - sent_value - fee);
        assert_eq!(change, 40_000);
    }

    /// Migrated from libtonode `shield_transparent` (long `#[ignore]`d):
    /// shielding transparent funds proposes without error, consuming the
    /// transparent output into shielded change minus the fee. The original asserted
    /// nothing beyond the operations succeeding, so the offline proposal
    /// covers everything it protected.
    #[tokio::test]
    async fn shield_transparent() {
        let value = 100_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .transparent_output(value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal = client.propose_shield(zip32::AccountId::ZERO).await.unwrap();
        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        assert_eq!(step.transparent_inputs().len(), 1);
        let fee = u64::from(step.balance().fee_required());
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(change + fee, value);
    }

    /// Migrated from libtonode `fast::mine_to_transparent_and_propose_shielding`:
    /// a four-transparent output shield proposes as a single step spending all four
    /// transparent outputs into one change output, with the zip317 fee for four
    /// transparent inputs plus the orchard action pair. The original
    /// mined the transparent outputs and waited out coinbase maturity. Propose logic
    /// detects coinbase through the stored transaction's transparent
    /// bundle (`spendable_transparent_outputs` demands 100 extra
    /// confirmations for it), and fabricated records carry no transparent
    /// bundle, so these transparent outputs present as ordinary mature ones and the
    /// proposal shape is identical.
    #[tokio::test]
    async fn four_transparent_output_shield_proposal_shape() {
        let transparent_output_value = 1_000_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .transparent_output(transparent_output_value)
        .transparent_output(transparent_output_value)
        .transparent_output(transparent_output_value)
        .transparent_output(transparent_output_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal = client.propose_shield(zip32::AccountId::ZERO).await.unwrap();
        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        assert_eq!(step.transparent_inputs().len(), 4);
        assert_eq!(u64::from(step.balance().fee_required()), 30_000);
        assert_eq!(step.balance().proposed_change().len(), 1);
        assert_eq!(
            u64::from(step.balance().proposed_change()[0].value()),
            4 * transparent_output_value - 30_000
        );
    }

    /// Migrated from libtonode `slow::zero_value_change`: a send that
    /// leaves exactly zero after the fee still proposes an orchard change
    /// output of value zero. The original mined the transaction and then
    /// counted one unspent zero-value note and one confirmed-spent funding
    /// note. The note-state bookkeeping it exercised is covered by the
    /// pepper-sync spend-status rig, and the load-bearing claim (the
    /// builder emits the zero-value change) is decided at proposal time.
    #[tokio::test]
    async fn zero_value_change() {
        let note_value = 100_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(note_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let fee = fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::IRONWOOD, true);
        let destination = synthetic_wallet::external_address(PoolType::IRONWOOD);
        let proposal = from_inputs::propose(
            &mut client,
            vec![(destination.as_str(), note_value - fee, None)],
        )
        .await
        .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        assert_eq!(u64::from(step.balance().fee_required()), fee);
        let change = step.balance().proposed_change();
        assert_eq!(change.len(), 1);
        assert_eq!(u64::from(change[0].value()), 0);
        assert_eq!(change[0].output_pool(), PoolType::IRONWOOD);
    }

    /// Migrated from libtonode `slow::zero_value_change_to_orchard_created`:
    /// same zero-value-change arithmetic on a cross-pool send. An 80_000
    /// payment to an external sapling address out of a 100_000 orchard note
    /// costs exactly the 20_000 cross-pool fee, so the ironwood change
    /// output is proposed at value zero.
    #[tokio::test]
    async fn zero_value_change_to_ironwood_created() {
        let note_value = 100_000;
        let sent_value = 80_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(note_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination = synthetic_wallet::external_address(PoolType::SAPLING);
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), sent_value, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let fee = fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::SAPLING, true);
        assert_eq!(u64::from(step.balance().fee_required()), fee);
        assert_eq!(note_value - sent_value - fee, 0);
        let change = step.balance().proposed_change();
        assert_eq!(change.len(), 1);
        assert_eq!(u64::from(change[0].value()), 0);
        assert_eq!(change[0].output_pool(), PoolType::IRONWOOD);
    }

    /// Spending a legacy Orchard note on a post-NU6.3 chain must leave the
    /// change in the **Orchard** pool, not route it to Ironwood. ZIP 318
    /// disables ordinary *payments* into the Orchard pool once NU6.3 activates
    /// "while still permitting change"; the turnstile (ZIP 2006) blocks value
    /// *entering* Orchard, and change funded by an Orchard input never leaves
    /// it, so an Orchard change output nets the pool down and stays
    /// consensus-valid. Keeping change in the source pool is the privacy policy
    /// for ordinary sends (a discussed decision): it reveals only the payment
    /// value crossing pools rather than migrating the whole note, and avoids
    /// stamping every send with an Orchard->Ironwood migration fingerprint.
    /// Deliberate Orchard->Ironwood movement is the migration engine's job, not
    /// an ordinary send's.
    #[tokio::test]
    async fn orchard_send_change_stays_orchard_post_nu6_3() {
        let note_value = 200_000;
        let sent_value = 50_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(note_value)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        // Post-NU6.3 the payment itself routes through Ironwood (ZIP 318), but
        // that must not drag the change out of Orchard.
        let destination = synthetic_wallet::external_address(PoolType::IRONWOOD);
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), sent_value, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let change = step.balance().proposed_change();
        assert_eq!(change.len(), 1);
        assert!(
            u64::from(change[0].value()) > 0,
            "the send must leave real change for the pool assertion to bite"
        );
        assert_eq!(
            change[0].output_pool(),
            PoolType::ORCHARD,
            "change from spending a legacy Orchard note must stay in Orchard \
             post-NU6.3: ZIP 318 permits Orchard change, and the privacy policy \
             keeps it in the source pool instead of migrating on every send"
        );
    }

    /// Migrated from libtonode `fast::tex::send_to_tex`: a payment to a
    /// TEX address proposes as the ZIP-320 two-step: shield to an
    /// ephemeral transparent output, then the transparent leg to the TEX
    /// destination funded entirely by step one. The original's only
    /// proposal-level assertion was the step count. The offline version
    /// also pins the inter-step wiring. The transmission half (both steps
    /// mined, three wallet records) retires with the LocalNet original.
    #[tokio::test]
    async fn send_to_tex() {
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::value::Zatoshis;

        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .ironwood_note(5_000_000)
        .build();
        let mut client = LightClient::new_for_test(wallet).await;

        // A TEX destination derived from an external wallet's first
        // transparent address, as ZIP 320 prescribes.
        let tex_address = synthetic_wallet::external_tex_address();

        let request = TransactionRequest::new(vec![Payment::without_memo(
            zcash_address::ZcashAddress::try_from_encoded(&tex_address).unwrap(),
            Zatoshis::from_u64(100_000).unwrap(),
        )])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();

        assert_eq!(proposal.steps().len(), 2);
        let transparent_leg = proposal.steps().last();
        assert!(
            !transparent_leg.prior_step_inputs().is_empty(),
            "the transparent leg spends step one's ephemeral output"
        );
    }

    /// Migrated from the chain_generics `ignore_dust_inputs` fixture's
    /// load-bearing half: note selection excludes dust inputs. From a
    /// wallet holding four 1_000-zat dust notes and one 50_000-zat note
    /// in each shielded pool, a 10_000-zat send selects exactly the one
    /// viable ironwood note and none of the dust.
    #[tokio::test]
    async fn dust_inputs_are_ignored() {
        let builder = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        );
        let wallet = [1_000, 1_000, 1_000, 1_000, 50_000]
            .into_iter()
            .fold(builder, |builder, value| {
                builder.ironwood_note(value).sapling_note(value)
            })
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination =
            synthetic_wallet::external_address(PoolType::Shielded(ShieldedPool::Ironwood));
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), 10_000, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let selected_values: Vec<u64> = step
            .shielded_inputs()
            .expect("a shielded-funds send selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        assert_eq!(
            selected_values,
            [50_000],
            "exactly the viable ironwood note, none of the dust"
        );
        assert_eq!(
            u64::from(step.balance().fee_required()),
            fee_tables::one_to_one(Some(ShieldedPool::Ironwood), PoolType::IRONWOOD, true)
        );
    }

    /// Migrated from the chain_generics `note_selection_order` fixture's
    /// load-bearing half: from notes of 10/20/30/40 thousand zats, a
    /// 40_000-zat send selects the two-note covering set that leaves the
    /// least change, not more notes and not a higher-value covering set.
    #[tokio::test]
    async fn note_selection_covers_target_with_minimal_change() {
        let builder = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        );
        let wallet = [10_000, 20_000, 30_000, 40_000]
            .into_iter()
            .fold(builder, |builder, value| builder.sapling_note(value))
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let destination =
            synthetic_wallet::external_address(PoolType::Shielded(ShieldedPool::Ironwood));
        let proposal =
            from_inputs::propose(&mut client, vec![(destination.as_str(), 40_000, None)])
                .await
                .unwrap();

        assert_eq!(proposal.steps().len(), 1);
        let step = proposal.steps().first();
        let selected_values: Vec<u64> = step
            .shielded_inputs()
            .expect("a shielded-funds send selects shielded inputs")
            .notes()
            .iter()
            .map(|note| u64::from(note.note().value()))
            .collect();
        let selected_total: u64 = selected_values.iter().sum();
        let fee = u64::from(step.balance().fee_required());
        let change: u64 = step
            .balance()
            .proposed_change()
            .iter()
            .map(|change| u64::from(change.value()))
            .sum();
        assert_eq!(selected_values.len(), 2, "selected: {selected_values:?}");
        assert_eq!(selected_total, 40_000 + fee + change);
        // The fixture's guarantee: with 10_000-granular notes available,
        // any selection leaving 10_000 or more change used a bigger note
        // than necessary.
        assert!(change < 10_000, "change {change} implies oversized inputs");
    }
}

/// The propose/send family must never read wallet state a running engine
/// could be mutating, and a pause it takes must serve a pending proposal,
/// never outliving one. Each test here pins one way the imperative pause
/// discipline violates that contract. All four run red until the stored
/// pause discipline lands later on this branch.
#[cfg(test)]
mod sync_pause_contract {
    use std::sync::atomic;

    use pepper_sync::wallet::SyncMode;
    use zcash_protocol::PoolType;
    use zcash_protocol::value::Zatoshis;

    use crate::data::receivers::{Receiver, transaction_request_from_receivers};
    use crate::lightclient::LightClient;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::LightWallet;

    /// A synthetic-wallet client whose sync-mode atomic reads `Running`,
    /// simulating a consumer whose background sync engine is between
    /// batches. No engine task exists, so every mode transition observed
    /// (or leaked) is the code under test's own.
    async fn client_with_running_engine(wallet: LightWallet) -> LightClient {
        let client = LightClient::new_for_test(wallet).await;
        client
            .sync_mode
            .store(SyncMode::Running as u8, atomic::Ordering::Release);
        client
    }

    /// The pause a proposal takes exists for the proposal it stores. A
    /// proposing call that fails stores nothing, so it must restore the
    /// engine on its way out. The imperative discipline pauses first and
    /// error-returns past every resume, leaving a consumer's background
    /// sync silently suspended with nothing pending.
    #[tokio::test]
    async fn failed_proposal_leaves_no_leaked_pause() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(10_000)
        .build();
        let mut client = client_with_running_engine(wallet).await;
        let request = transaction_request_from_receivers(vec![Receiver::new(
            synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
            Zatoshis::const_from_u64(50_000),
            None,
        )])
        .unwrap();

        let result = client.propose_send(request, zip32::AccountId::ZERO).await;

        assert!(result.is_err(), "a 50_000 send from 10_000 must fail");
        assert_eq!(
            client.sync_mode(),
            SyncMode::Running,
            "a failed proposal must leave the engine as it found it"
        );
    }

    /// A shield proposal must not come into existence while the engine is
    /// running: the proposal reads spendable transparent outputs the engine mutates.
    /// `propose_send` pauses for exactly this reason. The shield path
    /// never did.
    #[tokio::test]
    async fn shield_proposal_is_never_created_under_a_running_engine() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .transparent_output(100_000)
        .build();
        let mut client = client_with_running_engine(wallet).await;

        let result = client.propose_shield(zip32::AccountId::ZERO).await;

        assert!(
            result.is_err() || client.sync_mode() != SyncMode::Running,
            "a shield proposal was created while the engine ran"
        );
    }

    /// `quick_shield` goes further than proposing: it builds and stores
    /// signed transactions, so its first wallet read must already run
    /// under a pause. Simulate the engine mid-batch by holding the
    /// wallet write lock: the call blocks on that lock, so if the mode
    /// still reads `Running` while the call is in flight, the build began
    /// without pausing the engine first.
    #[tokio::test]
    async fn quick_shield_never_builds_under_a_running_engine() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .transparent_output(100_000)
        .build();
        let mut client = client_with_running_engine(wallet).await;
        let sync_mode = client.sync_mode.clone();
        let wallet_handle = client.wallet().clone();
        let engine_holds_wallet = wallet_handle.write().await;

        let call = tokio::spawn(async move {
            let _offline_transmission_failure = client.quick_shield(zip32::AccountId::ZERO).await;
        });
        // The current-thread runtime polls the spawned call until it
        // blocks on the held wallet lock.
        tokio::task::yield_now().await;

        assert_ne!(
            SyncMode::from_atomic_u8(&sync_mode).unwrap(),
            SyncMode::Running,
            "quick_shield began its wallet reads while the engine ran"
        );

        drop(engine_holds_wallet);
        call.await.unwrap();
    }

    /// The send-all proposal is `propose_send_all_shielded_funds`'s first wallet read
    /// and must already run under a pause. Simulate the engine mid-batch
    /// by holding the wallet write lock: the proposal blocks on that lock,
    /// so if the engine's mode still reads `Running` while the call is in
    /// flight, the call began its reads without pausing the engine first.
    #[tokio::test]
    async fn send_all_sizing_runs_under_pause() {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(100_000)
        .build();
        let mut client = client_with_running_engine(wallet).await;
        let sync_mode = client.sync_mode.clone();
        let wallet_handle = client.wallet().clone();
        let engine_holds_wallet = wallet_handle.write().await;

        let address = synthetic_wallet::external_zcash_address(PoolType::ORCHARD);
        let call = tokio::spawn(async move {
            client
                .propose_send_all_shielded_funds(address, None, zip32::AccountId::ZERO)
                .await
        });
        // The current-thread runtime polls the spawned call until it
        // blocks on the held wallet lock.
        tokio::task::yield_now().await;

        assert_ne!(
            SyncMode::from_atomic_u8(&sync_mode).unwrap(),
            SyncMode::Running,
            "the send-all sizing began while the engine ran"
        );

        drop(engine_holds_wallet);
        call.await.unwrap().unwrap();
    }

    /// A request against a running-engine client that a proposal succeeds
    /// for, shared by the stored-pause protocol tests below.
    async fn client_with_stored_proposal() -> LightClient {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(100_000)
        .build();
        let mut client = client_with_running_engine(wallet).await;
        let request = transaction_request_from_receivers(vec![Receiver::new(
            synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
            Zatoshis::const_from_u64(10_000),
            None,
        )])
        .unwrap();
        client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        client
    }

    /// A successful proposal holds its pause for as long as the
    /// proposal is stored: the engine stays paused, so the state the
    /// proposal selected against cannot shift before the send builds it.
    #[tokio::test]
    async fn proposing_holds_the_pause_for_the_stored_proposal() {
        let client = client_with_stored_proposal().await;

        assert_eq!(
            client.sync_mode(),
            SyncMode::Paused,
            "a stored proposal must hold the engine paused"
        );
    }

    /// Clearing a stored proposal (the decline path of the two-phase
    /// send) restores the engine to the mode it held before proposing.
    /// Previously the pause outlived the declined proposal until some
    /// later send opted into resuming.
    #[tokio::test]
    async fn clearing_the_proposal_restores_the_engine() {
        let mut client = client_with_stored_proposal().await;

        client.clear_proposal().await;

        assert_eq!(
            client.sync_mode(),
            SyncMode::Running,
            "declining a proposal must restore the engine"
        );
    }

    /// An Indexerless send attempt fails before consuming the stored
    /// proposal (ADR 0006), so the proposal and the pause guarding
    /// it survive for retry once an Indexer is configured.
    #[tokio::test]
    async fn offline_send_failure_keeps_the_proposal_guarded() {
        let mut client = client_with_stored_proposal().await;

        let result = client.send_stored_proposal(true).await;

        assert!(result.is_err(), "an Indexerless send must fail");
        assert_eq!(
            client.sync_mode(),
            SyncMode::Paused,
            "a send that consumed nothing must release nothing"
        );
    }
}

#[cfg(test)]
mod op_return {
    use pepper_sync::keys::transparent::TransparentScope;
    use zcash_address::ZcashAddress;
    use zcash_protocol::TxId;
    use zcash_protocol::value::Zatoshis;

    use crate::data::proposal::{ZingoProposal, total_payment_amount};
    use crate::lightclient::LightClient;
    use crate::lightclient::error::{LightClientError, SendError};
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;
    use crate::wallet::error::WalletError;
    use crate::wallet::keys::unified::ReceiverSelection;
    use crate::wallet::transparent::OpReturnData;

    const ACCOUNT: zip32::AccountId = zip32::AccountId::ZERO;
    const PAYLOAD: &[u8] = b"zingolib op_return payload";

    async fn client() -> LightClient {
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .orchard_note(1_000_000)
        .build();
        LightClient::new_for_test(wallet).await
    }

    fn data() -> OpReturnData {
        OpReturnData::new(PAYLOAD.to_vec()).unwrap()
    }

    /// The proposal is stored as an OP_RETURN proposal. The deshield pays
    /// the amount plus the OP_RETURN fee to the next Refund-scope address.
    /// The total fee is the sum of both fees. The address is not reserved.
    #[tokio::test]
    async fn proposal_is_stored_and_reports_both_fees() {
        let mut client = client().await;
        let amount = Zatoshis::const_from_u64(100_000);

        let proposal = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                amount,
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();

        assert_eq!(proposal.amount(), amount);
        assert_eq!(proposal.data(), &data());
        assert!(u64::from(proposal.op_return_fee()) >= 10_000);
        assert_eq!(u64::from(proposal.op_return_fee()) % 5_000, 0);
        assert_eq!(
            total_payment_amount(proposal.deshield()).unwrap(),
            (amount + proposal.op_return_fee()).unwrap(),
            "the deshield pays the amount plus the OP_RETURN fee"
        );
        assert_eq!(
            proposal.total_fee().unwrap(),
            (proposal.deshield_fee().unwrap() + proposal.op_return_fee()).unwrap()
        );

        let mut wallet = client.wallet().write().await;
        let stored = wallet.take_proposal().expect("proposal stored");
        assert!(matches!(stored, ZingoProposal::OpReturn(_)));
        let (next_id, next_address) = wallet.derive_refund_addresses(1, ACCOUNT).unwrap()[0];
        assert_eq!(
            proposal.source_address(),
            &next_address,
            "the deshield pays the next Refund-scope address"
        );
        assert!(
            !wallet.transparent_addresses().contains_key(&next_id),
            "proposing does not reserve the address"
        );
    }

    /// A stored proposal whose deshield was transmitted is kept: proposing
    /// again is refused until `send_stored_proposal` resumes it.
    #[tokio::test]
    async fn proposing_is_refused_while_a_deshielded_proposal_waits() {
        let mut client = client().await;
        let amount = Zatoshis::const_from_u64(100_000);
        let proposal = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                amount,
                data(),
                ACCOUNT,
            )
            .await
            .expect("a funded wallet proposes to a transparent recipient");
        let deshield_txid = TxId::from_bytes([9; 32]);
        client
            .wallet()
            .write()
            .await
            .store_proposal(ZingoProposal::OpReturn(
                proposal.with_deshield_txid(deshield_txid),
            ));

        let refused = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                amount,
                data(),
                ACCOUNT,
            )
            .await;

        assert!(matches!(
            refused,
            Err(LightClientError::SendError(SendError::OpReturnResumePending { deshield_txid: txid }))
                if txid == deshield_txid
        ));
        let stored = client
            .wallet()
            .write()
            .await
            .take_proposal()
            .expect("the refusal leaves the waiting proposal stored");
        assert!(matches!(
            stored,
            ZingoProposal::OpReturn(kept) if kept.deshield_txid() == Some(deshield_txid)
        ));
    }

    /// Proposing twice derives the same source address. Neither call
    /// reserves it.
    #[tokio::test]
    async fn proposing_does_not_reserve_the_source_address() {
        let mut client = client().await;
        let amount = Zatoshis::const_from_u64(100_000);

        let first = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                amount,
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();
        let second = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                amount,
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();

        assert_eq!(first.source_address(), second.source_address());
        let wallet = client.wallet().read().await;
        assert!(
            wallet
                .transparent_addresses()
                .keys()
                .all(|id| id.scope() != TransparentScope::Refund),
            "no Refund-scope address was reserved"
        );
    }

    /// The network of the test wallet.
    async fn network(client: &LightClient) -> zcash_protocol::consensus::NetworkType {
        use zcash_protocol::consensus::Parameters as _;
        client.wallet().read().await.chain_type().network_type()
    }

    /// The TEX addresses the change memo of the deshield records.
    fn deshield_tex_recipients(
        proposal: &crate::data::proposal::OpReturnProposal,
    ) -> Vec<zl_common::memo::TexHash> {
        let change_memo = proposal
            .deshield()
            .steps()
            .first()
            .balance()
            .proposed_change()[0]
            .memo()
            .expect("the deshield change carries the wallet's encoded memo");
        let Ok(zcash_protocol::memo::Memo::Arbitrary(encoded)) =
            zcash_protocol::memo::Memo::try_from(change_memo)
        else {
            panic!("the wallet's encoded memo is an arbitrary memo")
        };
        zl_common::memo::parse_zingo_memo(*encoded)
            .expect("the wallet reads the memo it wrote")
            .into_tex_recipients()
    }

    /// A TEX recipient is accepted. The proposal pays the P2PKH hash it
    /// wraps, and the change memo of the deshield records it.
    #[tokio::test]
    async fn tex_recipient_is_accepted() {
        use zcash_address::ToAddress as _;
        use zcash_transparent::address::TransparentAddress;
        let mut client = client().await;
        let hash = [4u8; 20];
        let tex = zcash_address::ZcashAddress::from_tex(network(&client).await, hash).encode();

        let proposal = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(&tex).expect("tex address parses"),
                Zatoshis::const_from_u64(100_000),
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();

        assert_eq!(
            proposal.recipient(),
            &TransparentAddress::PublicKeyHash(hash)
        );
        assert_eq!(deshield_tex_recipients(&proposal), [hash]);
    }

    /// A P2PKH recipient is recorded as no TEX address.
    #[tokio::test]
    async fn p2pkh_recipient_records_no_tex_address() {
        use zcash_address::ToAddress as _;
        let mut client = client().await;
        let p2pkh =
            zcash_address::ZcashAddress::from_transparent_p2pkh(network(&client).await, [4u8; 20]);

        let proposal = client
            .propose_send_with_op_return(p2pkh, Zatoshis::const_from_u64(100_000), data(), ACCOUNT)
            .await
            .expect("a funded client proposes an OP_RETURN send to a P2PKH address");

        assert!(deshield_tex_recipients(&proposal).is_empty());
    }

    /// A P2SH recipient is accepted.
    #[tokio::test]
    async fn p2sh_recipient_is_accepted() {
        use zcash_address::ToAddress as _;
        use zcash_transparent::address::TransparentAddress;
        let mut client = client().await;
        let hash = [5u8; 20];
        let p2sh = zcash_address::ZcashAddress::from_transparent_p2sh(network(&client).await, hash)
            .encode();

        let proposal = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(&p2sh).expect("p2sh address parses"),
                Zatoshis::const_from_u64(100_000),
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();

        assert_eq!(proposal.recipient(), &TransparentAddress::ScriptHash(hash));
    }

    /// A shielded recipient is refused. Nothing is stored.
    #[tokio::test]
    async fn shielded_recipient_is_refused() {
        let mut client = client().await;
        let unified = {
            let mut wallet = client.wallet().write().await;
            let (_, address) = wallet
                .generate_unified_address(ReceiverSelection::orchard_only(), ACCOUNT)
                .unwrap();
            address.encode(&wallet.chain_type())
        };

        let result = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(&unified).expect("unified address parses"),
                Zatoshis::const_from_u64(100_000),
                data(),
                ACCOUNT,
            )
            .await;

        assert!(matches!(
            result,
            Err(LightClientError::SendError(SendError::OpReturn(
                WalletError::OpReturnRecipientNotTransparent
            )))
        ));
        assert!(client.wallet().write().await.take_proposal().is_none());
    }

    /// Insufficient shielded funds fail at the deshield proposal.
    #[tokio::test]
    async fn insufficient_funds_fail_at_the_deshield() {
        let mut client = client().await;

        let result = client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                Zatoshis::const_from_u64(5_000_000),
                data(),
                ACCOUNT,
            )
            .await;

        assert!(matches!(
            result,
            Err(LightClientError::SendError(SendError::ProposeSendError(_)))
        ));
    }

    /// Offline calculation refuses an OP_RETURN proposal and keeps it
    /// stored.
    #[tokio::test]
    async fn calculate_refuses_and_preserves_the_proposal() {
        let mut client = client().await;
        client
            .propose_send_with_op_return(
                ZcashAddress::try_from_encoded(crate::testutils::test_vectors::EXT_TADDR)
                    .expect("EXT_TADDR parses"),
                Zatoshis::const_from_u64(100_000),
                data(),
                ACCOUNT,
            )
            .await
            .unwrap();

        let result = client.calculate_stored_proposal().await;

        assert!(matches!(
            result,
            Err(LightClientError::SendError(
                SendError::OpReturnNotCalculable
            ))
        ));
        assert!(matches!(
            client.wallet().write().await.take_proposal(),
            Some(ZingoProposal::OpReturn(_))
        ));
    }
}

#[cfg(test)]
mod transparent_dust {
    use zcash_address::ZcashAddress;
    use zcash_address::unified::{PqP2shReceiver, PqScheme};
    use zcash_keys::address::{Address, Receiver, UnifiedAddress};
    use zcash_primitives::transaction::fees::transparent::PQ_OUTPUT_DUST_THRESHOLD;
    use zcash_protocol::PoolType;
    use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade, Parameters};
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_protocol::value::Zatoshis;

    use crate::data::proposal::ProportionalFeeProposal;
    use crate::lightclient::LightClient;
    use crate::testutils::lightclient::from_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::error::ProposeSendError;
    use crate::wallet::transparent::OpReturnData;

    const ACCOUNT: zip32::AccountId = zip32::AccountId::ZERO;
    const FUNDS: u64 = 1_000_000;
    const LEGACY_DUST_LIMIT: Zatoshis = Zatoshis::const_from_u64(54);
    const ONE_ZATOSHI: Zatoshis = Zatoshis::const_from_u64(1);

    #[derive(Clone, Copy, Debug)]
    enum Route {
        TransparentPayment,
        TexPayment,
        PostQuantumPayment,
        SendAll,
        OpReturnSend,
    }

    const ROUTES: [Route; 5] = [
        Route::TransparentPayment,
        Route::TexPayment,
        Route::PostQuantumPayment,
        Route::SendAll,
        Route::OpReturnSend,
    ];

    impl Route {
        fn dust_limit(self) -> Zatoshis {
            match self {
                Route::PostQuantumPayment => PQ_OUTPUT_DUST_THRESHOLD,
                Route::TransparentPayment
                | Route::TexPayment
                | Route::SendAll
                | Route::OpReturnSend => LEGACY_DUST_LIMIT,
            }
        }
    }

    async fn client_after_nu8(funds: u64) -> LightClient {
        let heights = LocalNetwork::new(&[
            (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(1)),
            (NetworkUpgrade::Nu7, BlockHeight::from_u32(2)),
            (NetworkUpgrade::Nu8, BlockHeight::from_u32(3)),
        ])
        .expect("the steps activate the upgrades in order");
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .activation_heights(heights)
        .ironwood_note(funds)
        .build();
        LightClient::new_for_test(wallet).await
    }

    fn transparent_outputs(proposal: &ProportionalFeeProposal) -> Vec<Zatoshis> {
        proposal
            .steps()
            .iter()
            .flat_map(|step| {
                let payments = step.transaction_request().payments();
                let paid = step
                    .payment_pools()
                    .iter()
                    .filter(|(_, pool)| **pool == PoolType::Transparent)
                    .filter_map(|(index, _)| payments.get(index)?.amount());
                let change = step
                    .balance()
                    .proposed_change()
                    .iter()
                    .filter(|change| change.output_pool() == PoolType::Transparent)
                    .map(|change| change.value());
                paid.chain(change).collect::<Vec<_>>()
            })
            .collect()
    }

    async fn outputs_of_payment(recipient: &str, value: Zatoshis) -> Vec<Zatoshis> {
        let request = from_inputs::transaction_request_from_send_inputs(vec![(
            recipient,
            value.into_u64(),
            None,
        )])
        .expect("the recipient is an encoded address and takes no memo");
        client_after_nu8(FUNDS)
            .await
            .preview_send(request, ACCOUNT)
            .await
            .map(|proposal| transparent_outputs(&proposal))
            .unwrap_or_default()
    }

    async fn outputs_of_send_all(value: Zatoshis) -> Vec<Zatoshis> {
        let recipient = synthetic_wallet::external_zcash_address(PoolType::Transparent);
        let sendable = client_after_nu8(FUNDS)
            .await
            .max_send_value(recipient.clone(), ACCOUNT)
            .await
            .expect("the note covers the fee");
        let fee = FUNDS - sendable.into_u64();
        client_after_nu8(fee + value.into_u64())
            .await
            .preview_send_all_shielded_funds(recipient, None, ACCOUNT)
            .await
            .map(|proposal| transparent_outputs(&proposal))
            .unwrap_or_default()
    }

    async fn outputs_of_op_return_send(value: Zatoshis) -> Vec<Zatoshis> {
        let data = OpReturnData::new(b"dust".to_vec()).expect("four bytes fit in an OP_RETURN");
        client_after_nu8(FUNDS)
            .await
            .create_op_return_proposal(
                synthetic_wallet::external_zcash_address(PoolType::Transparent),
                value,
                data,
                ACCOUNT,
            )
            .await
            .map(|proposal| {
                let mut outputs = transparent_outputs(proposal.deshield());
                outputs.push(proposal.amount());
                outputs
            })
            .unwrap_or_default()
    }

    async fn proposed_outputs(route: Route, value: Zatoshis) -> Vec<Zatoshis> {
        match route {
            Route::TransparentPayment => {
                let recipient = synthetic_wallet::external_address(PoolType::Transparent);
                outputs_of_payment(&recipient, value).await
            }
            Route::TexPayment => {
                outputs_of_payment(&synthetic_wallet::external_tex_address(), value).await
            }
            Route::PostQuantumPayment => {
                let network = client_after_nu8(FUNDS)
                    .await
                    .wallet()
                    .read()
                    .await
                    .chain_type()
                    .network_type();
                let recipient: ZcashAddress =
                    Receiver::PqP2sh(PqP2shReceiver::from_parts(PqScheme::BONSAI, [7; 32]))
                        .to_zcash_address(network);
                outputs_of_payment(&recipient.encode(), value).await
            }
            Route::SendAll => outputs_of_send_all(value).await,
            Route::OpReturnSend => outputs_of_op_return_send(value).await,
        }
    }

    #[tokio::test]
    async fn no_route_proposes_a_transparent_output_below_the_dust_limit() {
        let mut dust_outputs = Vec::new();
        for route in ROUTES {
            let limit = route.dust_limit();
            let value = (limit - ONE_ZATOSHI).expect("every dust limit exceeds one zatoshi");
            dust_outputs.extend(
                proposed_outputs(route, value)
                    .await
                    .into_iter()
                    .filter(|output| *output < limit)
                    .map(|output| (route, output)),
            );
        }
        assert!(dust_outputs.is_empty(), "{dust_outputs:?}");
    }

    #[tokio::test]
    async fn every_route_proposes_a_transparent_output_at_the_dust_limit() {
        for route in ROUTES {
            let limit = route.dust_limit();
            let outputs = proposed_outputs(route, limit).await;
            assert!(outputs.contains(&limit), "{route:?}: {outputs:?}");
        }
    }

    fn decoded(chain: &impl Parameters, address: &str) -> Address {
        Address::decode(chain, address).expect("the stranger wallet encodes for this chain type")
    }

    async fn addresses_of_every_kind(client: &LightClient) -> Vec<Address> {
        let chain = client.wallet().read().await.chain_type();
        let legacy = decoded(
            &chain,
            &synthetic_wallet::external_address(PoolType::Transparent),
        );
        let sapling = decoded(
            &chain,
            &synthetic_wallet::external_address(PoolType::SAPLING),
        );
        let (Address::Transparent(legacy_receiver), Address::Unified(sapling_unified)) =
            (&legacy, &sapling)
        else {
            panic!("the stranger wallet encodes a transparent and a unified address");
        };
        let sapling_beside_transparent = UnifiedAddress::from_receivers(
            None,
            sapling_unified.sapling().copied(),
            Some(*legacy_receiver),
            None,
            None,
        )
        .expect("the address holds two receivers");
        let post_quantum = UnifiedAddress::from_pq_p2sh_receiver(
            None,
            PqP2shReceiver::from_parts(PqScheme::BONSAI, [7; 32]),
            None,
            None,
        );
        vec![
            legacy,
            decoded(&chain, &synthetic_wallet::external_tex_address()),
            Address::Unified(Box::new(post_quantum)),
            Address::Unified(Box::new(sapling_beside_transparent)),
            decoded(
                &chain,
                &synthetic_wallet::external_address(PoolType::IRONWOOD),
            ),
        ]
    }

    #[tokio::test]
    async fn the_minimum_payment_value_is_the_smallest_one_that_proposes() {
        let client = client_after_nu8(FUNDS).await;
        let chain = client.wallet().read().await.chain_type();
        for address in addresses_of_every_kind(&client).await {
            let minimum = client.minimum_payment_value(&address).await;
            let recipient = address.encode(&chain);
            let preview = async |value: Zatoshis| {
                let request = from_inputs::transaction_request_from_send_inputs(vec![(
                    recipient.as_str(),
                    value.into_u64(),
                    None,
                )])
                .expect("the recipient is an encoded address and takes no memo");
                client.preview_send(request, ACCOUNT).await
            };

            let smallest = minimum.unwrap_or(ONE_ZATOSHI);
            let accepted = preview(smallest).await;
            assert!(accepted.is_ok(), "{recipient} {smallest:?}: {accepted:?}");

            if let Some(threshold) = minimum {
                let below = (threshold - ONE_ZATOSHI).expect("a threshold exceeds one zatoshi");
                assert!(
                    matches!(
                        preview(below).await,
                        Err(ProposeSendError::TransparentDust { value, threshold: refused_by })
                            if value == below && refused_by == threshold
                    ),
                    "{recipient} {below:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod sendall_shielded_within_the_transaction_limits {
    use std::collections::BTreeSet;

    use pepper_sync::wallet::{OutputId, OutputInterface as _};
    use zcash_client_backend::data_api::error::Error as ProposalError;
    use zcash_client_backend::proposal::MaxTransactionSize;
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::PoolType;
    use zcash_protocol::value::Zatoshis;

    use super::proposal_shape::first_step_note_values;
    use crate::data::proposal::ProportionalFeeProposal;
    use crate::lightclient::LightClient;
    use crate::testutils::mock_activation_heights;
    use crate::testutils::synthetic_wallet::{
        self, FRAGMENTED_NOTE_VALUE, SyntheticWalletBuilder, fragmented_orchard_wallet,
    };
    use crate::testutils::test_vectors::seeds;
    use crate::wallet::LightWallet;
    use crate::wallet::error::ProposeSendError;
    use crate::wallet::propose::recipient_amount;

    const ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT: u32 = 150;
    const SAPLING_NOTES_BEYOND_THE_ACTION_LIMIT: u32 = 400;
    const SPENDING_TXID: TxId = TxId::from_bytes([9; 32]);

    fn sendall_shielded(
        wallet: &mut LightWallet,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        wallet.create_sendall_shielded_proposal(
            synthetic_wallet::external_zcash_address(PoolType::IRONWOOD),
            None,
            zip32::AccountId::ZERO,
        )
    }

    fn assert_within_the_limits(proposal: &ProportionalFeeProposal, wallet: &LightWallet) {
        let chain_type = wallet.chain_type();
        let size =
            proposal.check_transaction_size(&chain_type, MaxTransactionSize::ZIP_273_DEFAULT);
        assert!(size.is_ok(), "{size:?}");
        let actions = proposal.check_shielded_action_limits(&chain_type);
        assert!(actions.is_ok(), "{actions:?}");
    }

    #[test]
    fn a_sendall_shielded_of_many_orchard_notes_fits_the_relay_limit() {
        let mut wallet = fragmented_orchard_wallet(ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT);

        let proposal =
            sendall_shielded(&mut wallet).expect("the largest notes that fit cover the fee");

        assert_within_the_limits(&proposal, &wallet);
    }

    #[test]
    fn a_sendall_shielded_of_many_sapling_notes_fits_the_action_limits() {
        let mut wallet = (0..SAPLING_NOTES_BEYOND_THE_ACTION_LIMIT)
            .fold(
                SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED)
                    .activation_heights(mock_activation_heights())
                    .tip(SAPLING_NOTES_BEYOND_THE_ACTION_LIMIT + 2),
                |builder, _| builder.sapling_note(FRAGMENTED_NOTE_VALUE),
            )
            .build();

        let proposal =
            sendall_shielded(&mut wallet).expect("the largest notes that fit cover the fee");

        assert_within_the_limits(&proposal, &wallet);
    }

    fn estimated_size_of_a_sendall_shielded(note_count: u32) -> usize {
        let mut wallet = fragmented_orchard_wallet(note_count);
        sendall_shielded(&mut wallet)
            .expect("a few notes fit one transaction")
            .estimated_serialized_size(&wallet.chain_type())
    }

    #[test]
    fn a_sendall_shielded_spends_the_largest_notes_until_one_more_would_not_fit() {
        const FEW_NOTES: u32 = 20;
        let ascending: Vec<u64> = (1..=u64::from(ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT))
            .map(|rank| rank * FRAGMENTED_NOTE_VALUE)
            .collect();
        let mut wallet = ascending
            .iter()
            .fold(
                SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED)
                    .tip(ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT + 2),
                |builder, value| builder.orchard_note(*value),
            )
            .build();

        let proposal =
            sendall_shielded(&mut wallet).expect("the largest notes that fit cover the fee");

        let mut spent = first_step_note_values(&proposal);
        spent.sort_unstable();
        let largest: Vec<u64> = ascending[ascending.len() - spent.len()..].to_vec();
        assert_eq!(spent, largest);

        let one_more_note = estimated_size_of_a_sendall_shielded(FEW_NOTES + 1)
            - estimated_size_of_a_sendall_shielded(FEW_NOTES);
        let size = proposal.estimated_serialized_size(&wallet.chain_type());
        assert!(
            size + one_more_note > MaxTransactionSize::ZIP_273_DEFAULT.bytes(),
            "{} notes take {size} bytes and leave room for {one_more_note} more",
            spent.len()
        );
    }

    #[tokio::test]
    async fn the_max_send_value_is_the_amount_the_sendall_shielded_pays() {
        let client = LightClient::new_for_test(fragmented_orchard_wallet(
            ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT,
        ))
        .await;
        let max = client
            .max_send_value(
                synthetic_wallet::external_zcash_address(PoolType::IRONWOOD),
                zip32::AccountId::ZERO,
            )
            .await
            .expect("the largest notes that fit cover the fee");

        let proposal = sendall_shielded(&mut *client.wallet().write().await)
            .expect("the largest notes that fit cover the fee");

        assert!(max > Zatoshis::ZERO);
        assert_eq!(max, recipient_amount(&proposal));
    }

    fn spend_the_inputs(wallet: &mut LightWallet, proposal: &ProportionalFeeProposal) -> usize {
        let spent: BTreeSet<OutputId> = proposal
            .steps()
            .first()
            .shielded_inputs()
            .expect("sendall_shielded spends shielded notes")
            .notes()
            .iter()
            .map(|note| note.internal_note_id().output_id())
            .collect();
        synthetic_wallet::mark_orchard_notes_spent(wallet, SPENDING_TXID, |note| {
            spent.contains(&note.output_id())
        });
        spent.len()
    }

    #[test]
    fn repeated_sendall_shielded_proposals_spend_every_note() {
        let mut wallet = fragmented_orchard_wallet(ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT);
        let mut notes_spent = 0;

        for _ in 0..ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT {
            match sendall_shielded(&mut wallet) {
                Ok(proposal) => {
                    assert_within_the_limits(&proposal, &wallet);
                    notes_spent += spend_the_inputs(&mut wallet, &proposal);
                }
                Err(ProposeSendError::Proposal(refusal))
                    if matches!(*refusal, ProposalError::InsufficientFunds { .. }) =>
                {
                    break;
                }
                Err(refusal) => panic!("{refusal:?} after {notes_spent} notes"),
            }
        }

        assert_eq!(
            notes_spent,
            usize::try_from(ORCHARD_NOTES_BEYOND_THE_SIZE_LIMIT)
                .expect("a test's note count fits usize")
        );
    }
}
