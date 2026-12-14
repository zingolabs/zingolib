//! Transparent keys and addresses

use zcash_keys::keys::transparent::{
    AccountPubKey, IncomingViewingKey, NonHardenedChildIndex, TransparentKeyScope,
};
use zcash_transparent::address::TransparentAddress;
use zip32::AccountId;

use crate::wallet::KeyIdInterface;

#[derive(Debug, thiserror::Error)]
pub enum DeriveAddressError {
    #[error(transparent)]
    Bip32(#[from] bip32::Error),
    #[error("post-quantum scope derives no legacy address")]
    PostQuantumScope,
}

/// Legacy address of a BIP 44 scope (post-quantum receivers come from the address book alone).
pub fn derive_address(
    account_pubkey: &AccountPubKey,
    scope: TransparentScope,
    address_index: NonHardenedChildIndex,
) -> Result<TransparentAddress, DeriveAddressError> {
    let address = match scope {
        TransparentScope::External => account_pubkey
            .derive_external_ivk()?
            .derive_address(address_index)?,
        TransparentScope::Internal => account_pubkey
            .derive_internal_ivk()?
            .derive_address(address_index)?,
        TransparentScope::Refund => account_pubkey
            .derive_ephemeral_ivk()?
            .derive_ephemeral_address(address_index)?,
        TransparentScope::PostQuantum | TransparentScope::PostQuantumInternal => {
            return Err(DeriveAddressError::PostQuantumScope);
        }
    };

    Ok(address)
}

/// Unique ID for transparent addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TransparentAddressId {
    account_id: AccountId,
    scope: TransparentScope,
    address_index: NonHardenedChildIndex,
}

impl TransparentAddressId {
    /// Construct from parts
    #[must_use]
    pub fn new(
        account_id: zip32::AccountId,
        scope: TransparentScope,
        address_index: NonHardenedChildIndex,
    ) -> Self {
        Self {
            account_id,
            scope,
            address_index,
        }
    }

    /// Gets address index
    #[must_use]
    pub fn address_index(&self) -> NonHardenedChildIndex {
        self.address_index
    }

    /// Gets address scope
    #[must_use]
    pub fn scope(&self) -> TransparentScope {
        self.scope
    }
}

impl KeyIdInterface for TransparentAddressId {
    fn account_id(&self) -> AccountId {
        self.account_id
    }
}

/// hd_keychain of one account's transparent receivers.
///
/// - `External`, `Internal`, `Refund` = `change` path level of the BIP 44 hierarchy
/// - `PostQuantum` = external scope of the ZIP 333 key tree (address index = ZIP 333 key index)
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum TransparentScope {
    External,
    Internal,
    Refund,
    PostQuantum,
    PostQuantumInternal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivationScheme {
    Bip44(TransparentKeyScope),
    Zip333(zip32::Scope),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    External,
    Internal,
    Refund,
}

impl std::fmt::Display for TransparentScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                TransparentScope::External => "external",
                TransparentScope::Internal => "internal",
                TransparentScope::Refund => "refund",
                TransparentScope::PostQuantum => "post_quantum",
                TransparentScope::PostQuantumInternal => "post_quantum_internal",
            }
        )
    }
}

impl TransparentScope {
    pub const ALL: [TransparentScope; 5] = [
        TransparentScope::External,
        TransparentScope::Internal,
        TransparentScope::Refund,
        TransparentScope::PostQuantum,
        TransparentScope::PostQuantumInternal,
    ];

    #[must_use]
    pub fn scheme(self) -> DerivationScheme {
        match self {
            TransparentScope::External => DerivationScheme::Bip44(TransparentKeyScope::EXTERNAL),
            TransparentScope::Internal => DerivationScheme::Bip44(TransparentKeyScope::INTERNAL),
            TransparentScope::Refund => DerivationScheme::Bip44(TransparentKeyScope::EPHEMERAL),
            TransparentScope::PostQuantum => DerivationScheme::Zip333(zip32::Scope::External),
            TransparentScope::PostQuantumInternal => {
                DerivationScheme::Zip333(zip32::Scope::Internal)
            }
        }
    }

    #[must_use]
    pub fn purpose(self) -> Purpose {
        match self {
            TransparentScope::External | TransparentScope::PostQuantum => Purpose::External,
            TransparentScope::Internal | TransparentScope::PostQuantumInternal => Purpose::Internal,
            TransparentScope::Refund => Purpose::Refund,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("transparent key scope outside external, internal and refund")]
pub struct UnsupportedTransparentKeyScope;

impl TryFrom<TransparentKeyScope> for TransparentScope {
    type Error = UnsupportedTransparentKeyScope;

    fn try_from(value: TransparentKeyScope) -> Result<Self, UnsupportedTransparentKeyScope> {
        if value == TransparentKeyScope::EXTERNAL {
            return Ok(TransparentScope::External);
        }
        if value == TransparentKeyScope::INTERNAL {
            return Ok(TransparentScope::Internal);
        }
        if value == TransparentKeyScope::EPHEMERAL {
            return Ok(TransparentScope::Refund);
        }

        Err(UnsupportedTransparentKeyScope)
    }
}

impl TryFrom<u8> for TransparentScope {
    type Error = std::io::Error;

    fn try_from(value: u8) -> std::io::Result<Self> {
        match value {
            0 => Ok(TransparentScope::External),
            1 => Ok(TransparentScope::Internal),
            2 => Ok(TransparentScope::Refund),
            3 => Ok(TransparentScope::PostQuantum),
            4 => Ok(TransparentScope::PostQuantumInternal),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid scope value",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use zcash_keys::keys::transparent::TransparentKeyScope;

    use super::{DerivationScheme, Purpose, TransparentScope};

    const PROPERTIES: [(TransparentScope, DerivationScheme, Purpose); 5] = [
        (
            TransparentScope::External,
            DerivationScheme::Bip44(TransparentKeyScope::EXTERNAL),
            Purpose::External,
        ),
        (
            TransparentScope::Internal,
            DerivationScheme::Bip44(TransparentKeyScope::INTERNAL),
            Purpose::Internal,
        ),
        (
            TransparentScope::Refund,
            DerivationScheme::Bip44(TransparentKeyScope::EPHEMERAL),
            Purpose::Refund,
        ),
        (
            TransparentScope::PostQuantum,
            DerivationScheme::Zip333(zip32::Scope::External),
            Purpose::External,
        ),
        (
            TransparentScope::PostQuantumInternal,
            DerivationScheme::Zip333(zip32::Scope::Internal),
            Purpose::Internal,
        ),
    ];

    #[test]
    fn every_scope_has_one_derivation_scheme_and_one_purpose() {
        assert_eq!(PROPERTIES.map(|(scope, _, _)| scope), TransparentScope::ALL);
        for (scope, scheme, purpose) in PROPERTIES {
            assert_eq!(scope.scheme(), scheme);
            assert_eq!(scope.purpose(), purpose);
        }
    }

    #[test]
    fn every_scope_is_read_back_from_the_byte_the_wallet_file_holds_for_it() {
        for scope in TransparentScope::ALL {
            let read = TransparentScope::try_from(scope as u8)
                .expect("the byte of a scope the wallet writes is a byte the wallet reads");
            assert_eq!(read, scope);
        }
    }
}
