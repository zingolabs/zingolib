//! The payment wallet: the one-account wallet derived from the payment
//! secret of a [`PaymentUri`]. A minter derives it to learn the payment
//! address. A claimant derives it as a temporary wallet, separate from the
//! user's own accounts, scans it from the birthday, and spends from it.

use std::num::NonZeroU32;

use bip0039::{English, Mnemonic};
use secrecy::ExposeSecret;

use super::uri::{PaymentUri, PaymentUriError};
use crate::config::{ChainType, WalletConfig};
use crate::wallet::error::WalletError;
use crate::wallet::keys::unified::UnifiedAddressId;
use crate::wallet::{
    LightWallet, PerformanceLevel, SyncConfig, TransparentAddressDiscovery, WalletSettings,
};

/// The confirmations a funding output needs before a claim can spend it.
/// Two anchor the claim one block below the tip, so a one-block
/// reorganization leaves it valid.
pub const SPEND_CONFIRMATIONS: NonZeroU32 =
    NonZeroU32::new(2).expect("two is a nonzero confirmation count");

const PAYMENT_ADDRESS_ID: UnifiedAddressId = UnifiedAddressId {
    account_id: zip32::AccountId::ZERO,
    address_index: 0,
};

/// Why a payment wallet could not be derived.
#[derive(Debug, thiserror::Error)]
pub enum PaymentWalletError {
    /// The URI is for another network, or its birthday is before NU6.3.
    #[error(transparent)]
    Uri(#[from] PaymentUriError),
    /// The wallet could not be built from the payment secret.
    #[error(transparent)]
    Wallet(#[from] Box<WalletError>),
}

/// Derives the payment wallet of `payment` on `chain`, after
/// [`PaymentUri::check_chain`].
///
/// The wallet is ZIP 32 account 0 of the BIP 39 seed of the payment secret,
/// with an empty passphrase. Its birthday is the birthday of the URI, it
/// spends after [`SPEND_CONFIRMATIONS`], and its sync stops at the chain
/// tip. It exists in memory only: nothing is written until a caller saves
/// it.
///
/// The wallet holds the spending key of the payment. Keep it apart from the
/// user's own accounts, and never offer its address for receiving.
pub fn payment_wallet(
    payment: &PaymentUri,
    chain: ChainType,
) -> Result<LightWallet, PaymentWalletError> {
    payment.check_chain(&chain)?;
    let wallet_error = |error| PaymentWalletError::from(Box::new(error));
    let mnemonic = Mnemonic::<English>::from_entropy(payment.entropy().expose_secret().as_slice())
        .map_err(|error| wallet_error(error.into()))?;
    LightWallet::new(
        chain,
        WalletConfig::MnemonicPhrase {
            mnemonic_phrase: mnemonic.into_phrase(),
            no_of_accounts: NonZeroU32::MIN,
            birthday: payment.birthday().into(),
            wallet_settings: WalletSettings {
                // A payment wallet holds one Ironwood output, so the scan
                // skips the transparent chain and stops at the tip.
                sync_config: SyncConfig {
                    transparent_address_discovery: TransparentAddressDiscovery::disabled(),
                    performance_level: PerformanceLevel::default(),
                    shutdown_on_completion: true,
                },
                min_confirmations: SPEND_CONFIRMATIONS,
            },
        },
    )
    .map_err(wallet_error)
}

/// The payment address: the default unified address of the payment wallet,
/// which holds an Orchard receiver only. The funding transaction pays the
/// amount plus the claim-fee reserve to it in one output.
pub fn payment_address(wallet: &LightWallet) -> Option<String> {
    wallet
        .unified_addresses()
        .get(&PAYMENT_ADDRESS_ID)
        .map(|address| address.encode(&wallet.chain_type()))
}

#[cfg(test)]
mod tests {
    use zcash_keys::address::UnifiedAddress;
    use zcash_keys::keys::UnifiedSpendingKey;
    use zcash_protocol::consensus::NetworkType;

    use super::*;

    const VECTOR_URI: &str = "https://claim.zingo.alt/payment-links/open#v3=WyJtYWluIiwiQUFBQUFBQUFBQUFBQUFBQUFBQUFBQSIsMzQ4MzE0MSwiMTAwMDAwMCIsImtuaWdodE1hZ2ljIiwxMS4xNywiSXQncyBhIGdyZWF0IGRheSB0byBzaGllbGQgeW91ciBaRUMg8J-boe-4jyJd";
    const VECTOR_PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn vector_uri() -> PaymentUri {
        PaymentUri::decode(VECTOR_URI).expect("the draft publishes this URI as valid")
    }

    #[test]
    fn the_draft_vector_derives_the_abandon_about_wallet() {
        let payment = vector_uri();
        let wallet =
            payment_wallet(&payment, ChainType::Mainnet).expect("the vector is a Mainnet payment");
        assert_eq!(wallet.mnemonic_phrase().as_deref(), Some(VECTOR_PHRASE));
        assert_eq!(wallet.birthday(), payment.birthday());
        assert_eq!(wallet.unified_key_store.len(), 1);
        assert_eq!(wallet.unified_addresses().len(), 1);
        assert_eq!(
            wallet.wallet_settings.min_confirmations,
            SPEND_CONFIRMATIONS
        );
    }

    #[test]
    fn the_payment_address_is_the_orchard_only_default_address_of_account_zero() {
        let wallet = payment_wallet(&vector_uri(), ChainType::Mainnet)
            .expect("the vector is a Mainnet payment");
        let seed = Mnemonic::<English>::from_phrase(VECTOR_PHRASE)
            .expect("the phrase is the BIP 39 sentence of sixteen zero bytes")
            .to_seed("");
        let orchard =
            UnifiedSpendingKey::from_seed(&ChainType::Mainnet, &seed, zip32::AccountId::ZERO)
                .expect("a 64-byte BIP 39 seed derives account zero")
                .to_unified_full_viewing_key()
                .orchard()
                .expect("a spending key holds an Orchard viewing key")
                .address_at(0u32, zip32::Scope::External);
        let expected = UnifiedAddress::from_receivers(Some(orchard), None, None, None, None)
            .expect("one Orchard receiver makes a unified address")
            .encode(&ChainType::Mainnet);
        assert_eq!(payment_address(&wallet), Some(expected));
    }

    #[test]
    fn a_payment_for_another_network_derives_no_wallet() {
        let error = payment_wallet(&vector_uri(), ChainType::Testnet).err();
        assert!(matches!(
            error,
            Some(PaymentWalletError::Uri(PaymentUriError::WrongNetwork {
                uri: NetworkType::Main,
                wallet: NetworkType::Test,
            }))
        ));
    }
}
