// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Signature verification: `verify_sender_signed_data_message_signatures`
//! and each scheme's `verify_authenticator`. Signatures are the ones
//! `sender_signed::validity_check` parsed.
//!
//! TODO: optimize. Secp256r1 (and so passkey) verification allocates inside
//! fastcrypto; zkLogin re-parses its inputs for each use and has no cache
//! of verified proofs; passkey client data goes through `serde_json`.

use blake2::Blake2b;
use blake2::digest::consts::U32;
use containers::Bump;
use fastcrypto::ed25519::{Ed25519PublicKey, Ed25519Signature};
use fastcrypto::hash::{HashFunction, Sha256};
use fastcrypto::secp256k1::{Secp256k1PublicKey, Secp256k1Signature};
use fastcrypto::secp256r1::{Secp256r1PublicKey, Secp256r1Signature};
use fastcrypto::secp384r1::{Secp384r1PublicKey, Secp384r1Signature};
use fastcrypto::traits::{ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa65::{MLDSA65PublicKey, MLDSA65Signature};
use fastcrypto_zkp::bn254::zk_login::OIDCProvider;
/// The JWK types a [`Verifier`] is built from.
pub use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use messages::base::SuiAddress;
use messages::signature::{CompressedSignature, MultiSig, PublicKey};
use messages::transaction::{SenderSignedData, TransactionKind, TxState};
use sui_protocol_config::{Chain, ProtocolConfig};

use crate::sender_signed::uses_secp384r1;
use crate::signature::{
    MLDSA65_SIG_LEN, ParsedSignature, Passkey, SECP384R1_SIG_LEN, ZkLoginAuthenticator, zklogin,
};
use crate::{Error, SuiErrorKind};

/// What verification needs from the epoch, as the reference's
/// `SignatureVerifier` holds it: the active JWKs and the verification
/// settings of the protocol config.
// The flags are the reference's `VerifyParams`, one per protocol setting.
pub struct Verifier {
    jwks: imbl::HashMap<JwkId, JWK>,
    supported_providers: Vec<OIDCProvider>,
    zk_login_env: ZkLoginEnv,
    verify_legacy_zklogin_address: bool,
    accept_zklogin_in_multisig: bool,
    accept_passkey_in_multisig: bool,
    /// The field is `mldsa65_auth`, which also gates simple ML-DSA-65
    /// signatures.
    accept_mldsa65_in_multisig: bool,
    /// The field is `secp384r1_auth`, which gates simple signatures and
    /// multisig members.
    accept_secp384r1: bool,
    zklogin_max_epoch_upper_bound_delta: Option<u64>,
    additional_multisig_checks: bool,
    validate_zklogin_public_identifier: bool,
}

impl Verifier {
    pub fn new(
        config: &ProtocolConfig,
        chain: Chain,
        jwks: impl IntoIterator<Item = (JwkId, JWK)>,
    ) -> Verifier {
        Verifier {
            jwks: jwks.into_iter().collect(),
            supported_providers: config
                .zklogin_supported_providers()
                .iter()
                .map(|s| {
                    s.parse()
                        .expect("the protocol config names known providers")
                })
                .collect(),
            // Testnet shares mainnet's proving key.
            zk_login_env: match chain {
                Chain::Mainnet | Chain::Testnet => ZkLoginEnv::Prod,
                Chain::Unknown => ZkLoginEnv::Test,
            },
            verify_legacy_zklogin_address: config.verify_legacy_zklogin_address(),
            accept_zklogin_in_multisig: config.accept_zklogin_in_multisig(),
            accept_passkey_in_multisig: config.accept_passkey_in_multisig(),
            accept_mldsa65_in_multisig: config.mldsa65_auth(),
            accept_secp384r1: config.secp384r1_auth(),
            zklogin_max_epoch_upper_bound_delta: config.zklogin_max_epoch_upper_bound_delta(),
            additional_multisig_checks: config.additional_multisig_checks(),
            validate_zklogin_public_identifier: config.validate_zklogin_public_identifier(),
        }
    }
}

fn invalid(what: impl Into<String>) -> Error {
    Error::new(SuiErrorKind::InvalidSignature { error: what.into() })
}

fn blake2b(parts: &[&[u8]]) -> [u8; 32] {
    use blake2::Digest as _;
    let mut hasher = Blake2b::<U32>::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// One signature per required signer, each signer's present, all valid.
/// `aliases` are the addresses each signer may sign as instead, which the
/// caller reads from the store; empty means none.
pub fn verify_signatures(
    tx: &SenderSignedData<'_, impl TxState>,
    signatures: &[ParsedSignature<'_>],
    epoch: u64,
    verifier: &Verifier,
    aliases: &[(SuiAddress, &[SuiAddress])],
    bump: &Bump,
) -> Result<SignerIndices, Error> {
    let Some(by_signer) = signer_mapping(tx, signatures, verifier, aliases, true, bump)? else {
        return Ok(SignerIndices::all(tx));
    };
    // The intent message is the intent's three bytes, then the data.
    let digest = blake2b(&[&[0, 0, 0], tx.data().bytes()]);
    for (address, i, key) in &by_signer {
        verify_authenticator(
            &signatures[*i],
            address,
            epoch,
            &digest,
            verifier,
            key.as_ref(),
        )?;
    }
    Ok(SignerIndices::of(tx, &by_signer, aliases))
}

/// A simple Ed25519 signature whose verification was left for a batch: its
/// key and signature as given, unparsed.
pub struct Ed25519Check {
    key: [u8; 32],
    signature: [u8; 64],
    digest: [u8; 32],
}

/// `verify_signatures`, except that simple Ed25519 signatures are pushed
/// onto `deferred` instead of verified, their keys not even parsed: the
/// transaction's signatures are valid if this passes and every check it
/// pushed verifies. An Ed25519 key's encoding is its bytes as given, so
/// they hash to the signer's address unparsed; a key that does not parse
/// fails its check. Errors may come in another order than
/// `verify_signatures` gives them, but there is one if and only if it gives
/// one or a pushed check fails.
pub fn verify_signatures_deferring_ed25519(
    tx: &SenderSignedData<'_, impl TxState>,
    signatures: &[ParsedSignature<'_>],
    epoch: u64,
    verifier: &Verifier,
    aliases: &[(SuiAddress, &[SuiAddress])],
    bump: &Bump,
    deferred: &mut containers::Vec<'_, Ed25519Check>,
) -> Result<SignerIndices, Error> {
    let Some(by_signer) = signer_mapping(tx, signatures, verifier, aliases, false, bump)? else {
        return Ok(SignerIndices::all(tx));
    };
    let digest = blake2b(&[&[0, 0, 0], tx.data().bytes()]);
    for (address, i, key) in &by_signer {
        match (&signatures[*i], key) {
            (ParsedSignature::Simple(bytes), None) if bytes[0] == 0 => {
                deferred.push(Ed25519Check {
                    key: bytes[65..97]
                        .try_into()
                        .expect("an Ed25519 key is 32 bytes"),
                    signature: bytes[1..65].try_into().expect("a signature is 64 bytes"),
                    digest,
                });
            }
            (signature, key) => {
                verify_authenticator(signature, address, epoch, &digest, verifier, key.as_ref())?;
            }
        }
    }
    Ok(SignerIndices::of(tx, &by_signer, aliases))
}

/// Whether every check verifies, as each would alone: ed25519-consensus
/// batch verification (ZIP 215) accepts exactly the batches whose
/// signatures each verify, as fastcrypto's single verification (the same
/// library) verifies them. Its random coefficients come from a generator
/// seeded once per batch from the OS.
pub fn verify_ed25519_batch(checks: &[Ed25519Check]) -> bool {
    use rand::SeedableRng as _;
    if checks.is_empty() {
        return true;
    }
    let mut batch = ed25519_consensus::batch::Verifier::new();
    for check in checks {
        batch.queue((
            ed25519_consensus::VerificationKeyBytes::from(check.key),
            ed25519_consensus::Signature::from(check.signature),
            &check.digest[..],
        ));
    }
    batch.verify(rand::rngs::StdRng::from_entropy()).is_ok()
}

/// Whether `check` verifies, as `verify_simple` verifies it.
pub fn verify_ed25519(check: &Ed25519Check) -> bool {
    let Ok(key) = Ed25519PublicKey::from_bytes(&check.key) else {
        return false;
    };
    let Ok(signature) = Ed25519Signature::from_bytes(&check.signature) else {
        return false;
    };
    key.verify(&check.digest, &signature).is_ok()
}

/// Each required signer's signature index, in signer order: the sender's,
/// then a sponsor's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SignerIndices {
    len: u8,
    indices: [u8; 2],
}

impl SignerIndices {
    pub fn as_slice(&self) -> &[u8] {
        &self.indices[..usize::from(self.len)]
    }

    /// A system transaction's: it uses all of its dummy signatures.
    fn all(tx: &SenderSignedData<'_, impl TxState>) -> SignerIndices {
        let len = required_signers(tx).iter().flatten().count() as u8;
        SignerIndices {
            len,
            indices: [0, 1],
        }
    }

    fn of(
        tx: &SenderSignedData<'_, impl TxState>,
        by_signer: &[SignerEntry],
        aliases: &[(SuiAddress, &[SuiAddress])],
    ) -> SignerIndices {
        let mut indices = SignerIndices::default();
        for signer in required_signers(tx).iter().flatten() {
            let index = accepted_signers(signer, aliases)
                .iter()
                .find_map(|a| {
                    by_signer
                        .iter()
                        .find(|(s, _, _)| s == a)
                        .map(|(_, i, _)| *i)
                })
                .expect("signer_mapping found a signature for every required signer");
            indices.indices[usize::from(indices.len)] = index as u8;
            indices.len += 1;
        }
        indices
    }
}

/// For each required signer (the sender, then a sponsor), the index of the
/// signature that signs for it or for one of its `aliases`: what the
/// reference's `verify_sender_signed_data_message_signatures` returns, and
/// what a consensus transaction's alias claim must match. Checks what
/// `verify_signatures` checks before verifying signatures, and no more.
pub fn signer_signature_indices(
    tx: &SenderSignedData<'_, impl TxState>,
    signatures: &[ParsedSignature<'_>],
    verifier: &Verifier,
    aliases: &[(SuiAddress, &[SuiAddress])],
    bump: &Bump,
) -> Result<SignerIndices, Error> {
    Ok(
        match signer_mapping(tx, signatures, verifier, aliases, true, bump)? {
            Some(by_signer) => SignerIndices::of(tx, &by_signer, aliases),
            None => SignerIndices::all(tx),
        },
    )
}

/// The sender, then the gas owner if it differs: the reference's
/// `required_signers`.
pub fn required_signers(tx: &SenderSignedData<'_, impl TxState>) -> [Option<SuiAddress>; 2] {
    let data = tx.data();
    let sponsor = (data.gas_data().owner != data.sender()).then_some(*data.gas_data().owner);
    [Some(*data.sender()), sponsor]
}

/// The addresses `signer` may sign as.
fn accepted_signers<'s>(
    signer: &'s SuiAddress,
    aliases: &[(SuiAddress, &'s [SuiAddress])],
) -> &'s [SuiAddress] {
    aliases
        .iter()
        .find(|(a, _)| a == signer)
        .map_or(std::slice::from_ref(signer), |(_, alias)| alias)
}

/// A signer, the index of its signature, and the signature's key if simple.
type SignerEntry = (SuiAddress, usize, Option<SimpleKey>);

/// Each signature's signer, in address order, with a later signature for an
/// address replacing an earlier one, as the reference's `BTreeMap`; after
/// checking the signature count and that every required signer signed.
/// A simple signature's key comes parsed, to verify with. `None` for a
/// system transaction, whose signatures are not checked.
fn signer_mapping<'b>(
    tx: &SenderSignedData<'_, impl TxState>,
    signatures: &[ParsedSignature<'_>],
    verifier: &Verifier,
    aliases: &[(SuiAddress, &[SuiAddress])],
    parse_ed25519: bool,
    bump: &'b Bump,
) -> Result<Option<containers::Vec<'b, SignerEntry>>, Error> {
    let required = required_signers(tx);
    let required_count = required.iter().flatten().count();
    if signatures.len() != required_count {
        return Err(Error::new(SuiErrorKind::SignerSignatureNumberMismatch {
            expected: required_count,
            actual: signatures.len(),
        }));
    }
    // User transactions were checked not to be system transactions.
    if !matches!(
        tx.data().kind(),
        TransactionKind::ProgrammableTransaction(_)
    ) {
        return Ok(None);
    }

    let mut by_signer = containers::Vec::with_capacity_in(2 * signatures.len(), bump);
    let mut insert = |address: SuiAddress, sig: usize, key: Option<SimpleKey>| match by_signer
        .iter_mut()
        .find(|(a, _, _)| *a == address)
    {
        Some(entry) => *entry = (address, sig, key),
        None => by_signer.push((address, sig, key)),
    };
    for (i, sig) in signatures.iter().enumerate() {
        if verifier.verify_legacy_zklogin_address
            && let ParsedSignature::ZkLogin { bytes, .. } = sig
        {
            let zk = zklogin(&bytes[1..]).expect("parsed before");
            insert(zklogin_padded_address(&zk.inputs), i, None);
        }
        let (address, key) = signer_address(sig, parse_ed25519)?;
        insert(address, i, key);
    }
    by_signer.sort_unstable_by_key(|(address, _, _)| address.0);

    for signer in required.iter().flatten() {
        let accepted = accepted_signers(signer, aliases);
        if !accepted
            .iter()
            .any(|a| by_signer.iter().any(|(s, _, _)| s == a))
        {
            let mut expected = String::new();
            for (i, a) in accepted.iter().enumerate() {
                if i > 0 {
                    expected.push_str(" or ");
                }
                expected.push_str(&a.to_string());
            }
            return Err(Error::new(SuiErrorKind::SignerSignatureAbsent {
                expected,
                actual: by_signer.iter().map(|(s, _, _)| s.to_string()).collect(),
            }));
        }
    }
    Ok(Some(by_signer))
}

/// The address a signature signs for, and a simple signature's parsed key:
/// unparsed for Ed25519 unless `parse_ed25519`.
fn signer_address(
    sig: &ParsedSignature<'_>,
    parse_ed25519: bool,
) -> Result<(SuiAddress, Option<SimpleKey>), Error> {
    Ok(match sig {
        // An Ed25519 key's encoding is its bytes as given.
        ParsedSignature::Simple(bytes) if bytes[0] == 0 && !parse_ed25519 => {
            (SuiAddress(blake2b(&[&[0], &bytes[65..]])), None)
        }
        // So is an ML-DSA-65 key's, and any of its length parses.
        ParsedSignature::Simple(bytes) if bytes[0] == 7 => {
            (SuiAddress(blake2b(&[&[7], simple_parts(bytes).2])), None)
        }
        ParsedSignature::Simple(bytes) => {
            let key = SimpleKey::parse(bytes[0], simple_parts(bytes).2)
                .ok_or_else(|| invalid("cannot parse public key"))?;
            let address = SuiAddress(blake2b(&[&[bytes[0]], key.as_bytes()]));
            (address, Some(key))
        }
        ParsedSignature::MultiSig(m) | ParsedSignature::MultiSigLegacy { multisig: m, .. } => {
            (multisig_address(m), None)
        }
        ParsedSignature::ZkLogin { bytes, .. } => {
            let zk = zklogin(&bytes[1..]).expect("parsed before");
            (zklogin_address(&zk.inputs), None)
        }
        ParsedSignature::Passkey(p) => (passkey_address(p), None),
    })
}

/// A simple signature's public key, parsed: decompressing it is most of the
/// cost of parsing, so it is parsed once, both to hash into the signer's
/// address and to verify with.
enum SimpleKey {
    Ed25519(Ed25519PublicKey),
    Secp256k1(Secp256k1PublicKey),
    Secp256r1(Secp256r1PublicKey),
    Secp384r1(Secp384r1PublicKey),
}

impl SimpleKey {
    fn parse(flag: u8, key: &[u8]) -> Option<SimpleKey> {
        Some(match flag {
            0 => SimpleKey::Ed25519(Ed25519PublicKey::from_bytes(key).ok()?),
            1 => SimpleKey::Secp256k1(Secp256k1PublicKey::from_bytes(key).ok()?),
            2 => SimpleKey::Secp256r1(Secp256r1PublicKey::from_bytes(key).ok()?),
            9 => SimpleKey::Secp384r1(Secp384r1PublicKey::from_bytes(key).ok()?),
            _ => return None,
        })
    }

    /// The key as fastcrypto re-encodes it, which is what addresses hash.
    fn as_bytes(&self) -> &[u8] {
        match self {
            SimpleKey::Ed25519(k) => k.as_bytes(),
            SimpleKey::Secp256k1(k) => k.as_bytes(),
            SimpleKey::Secp256r1(k) => k.as_bytes(),
            SimpleKey::Secp384r1(k) => k.as_bytes(),
        }
    }
}

/// A key as fastcrypto re-encodes it once parsed, which is what addresses
/// hash: a Secp256r1 key given in SEC1's compact form hashes compressed.
/// The key is the first `len` bytes.
fn canonical_key(flag: u8, key: &[u8]) -> Option<([u8; 33], usize)> {
    let key = SimpleKey::parse(flag, key)?;
    let bytes = key.as_bytes();
    let mut out = [0u8; 33];
    out.get_mut(..bytes.len())?.copy_from_slice(bytes);
    Some((out, bytes.len()))
}

fn key_flag_and_bytes<'k>(pk: &PublicKey<'k>) -> (u8, &'k [u8]) {
    match *pk {
        PublicKey::Ed25519(k) => (0, &k[..]),
        PublicKey::Secp256k1(k) => (1, &k[..]),
        PublicKey::Secp256r1(k) => (2, &k[..]),
        PublicKey::ZkLogin(k) => (5, k),
        PublicKey::Passkey(k) => (6, &k[..]),
        PublicKey::MLDSA65(k) => (7, &k[..]),
        PublicKey::Secp384r1(k) => (9, &k[..]),
    }
}

/// `flag || threshold || (flag || key || weight)*`, keys as given.
fn multisig_address(m: &MultiSig<'_>) -> SuiAddress {
    use blake2::Digest as _;
    let mut hasher = Blake2b::<U32>::new();
    hasher.update([3]);
    hasher.update(m.multisig_pk.threshold.to_le_bytes());
    for (pk, weight) in m.multisig_pk.pk_map {
        let (flag, bytes) = key_flag_and_bytes(pk);
        hasher.update([flag]);
        hasher.update(bytes);
        hasher.update([*weight]);
    }
    SuiAddress(hasher.finalize().into())
}

/// `flag || iss_len || iss || address_seed`, the seed without leading
/// zeros. The length is a `u8`, truncated as the reference truncates it.
fn zklogin_address(inputs: &fastcrypto_zkp::bn254::zk_login::ZkLoginInputs) -> SuiAddress {
    let iss = inputs.get_iss().as_bytes();
    SuiAddress(blake2b(&[
        &[5, iss.len() as u8],
        iss,
        inputs.get_address_seed().unpadded(),
    ]))
}

/// The legacy derivation: the public identifier, seed padded to 32 bytes.
fn zklogin_padded_address(inputs: &fastcrypto_zkp::bn254::zk_login::ZkLoginInputs) -> SuiAddress {
    let iss = inputs.get_iss().as_bytes();
    SuiAddress(blake2b(&[
        &[5, iss.len() as u8],
        iss,
        inputs.get_address_seed().padded(),
    ]))
}

fn passkey_address(p: &Passkey<'_>) -> SuiAddress {
    let (pk, len) = canonical_key(2, p.public_key).expect("checked when parsed");
    SuiAddress(blake2b(&[&[6], &pk[..len]]))
}

/// `GenericSignature::verify_authenticator`: the epoch, then the claims.
fn verify_authenticator(
    sig: &ParsedSignature<'_>,
    author: &SuiAddress,
    epoch: u64,
    digest: &[u8; 32],
    verifier: &Verifier,
    key: Option<&SimpleKey>,
) -> Result<(), Error> {
    match sig {
        ParsedSignature::Simple(bytes) => {
            if bytes[0] == 7 && !verifier.accept_mldsa65_in_multisig {
                return Err(invalid("ML-DSA-65 signatures not supported"));
            }
            if bytes[0] == 9 && !verifier.accept_secp384r1 {
                return Err(invalid("secp384r1 signatures not supported"));
            }
            verify_simple(bytes, Some(author), digest, key)
        }
        ParsedSignature::MultiSig(m) | ParsedSignature::MultiSigLegacy { multisig: m, .. } => {
            // As the reference's `get_zklogin_sigs`, every one parses before
            // any epoch is checked.
            let zklogins = || {
                m.sigs.iter().filter_map(|s| match s {
                    CompressedSignature::ZkLogin(z) => Some(parse_nested_zklogin(z)),
                    _ => None,
                })
            };
            if let Some(Err(e)) = zklogins().find(Result::is_err) {
                return Err(e);
            }
            for zk in zklogins() {
                zklogin_epoch(&zk?, epoch, verifier)?;
            }
            // The legacy format rejects Secp384r1 whatever the protocol
            // allows.
            if matches!(sig, ParsedSignature::MultiSigLegacy { .. }) && uses_secp384r1(m) {
                return Err(invalid(
                    "secp384r1 multisig members are not supported in the legacy multisig format",
                ));
            }
            verify_multisig(m, author, digest, verifier)
        }
        ParsedSignature::ZkLogin { bytes, .. } => {
            let zk = zklogin(&bytes[1..]).expect("parsed before");
            zklogin_epoch(&zk, epoch, verifier)?;
            verify_zklogin(&zk, author, digest, verifier)
        }
        ParsedSignature::Passkey(p) => verify_passkey(p, author, digest),
    }
}

/// `Signature::verify_secure`. `author` is `None` for a zkLogin's ephemeral
/// signature, which does not sign for its own key's address. `parsed` is
/// the signature's key if parsed already.
fn verify_simple(
    bytes: &[u8],
    author: Option<&SuiAddress>,
    digest: &[u8; 32],
    parsed: Option<&SimpleKey>,
) -> Result<(), Error> {
    let (flag, sig, pk) = simple_parts(bytes);
    let key_error = || {
        Error::new(SuiErrorKind::KeyConversionError(
            "Invalid public key".to_owned(),
        ))
    };
    let sig_error = || invalid("Fail to get pubkey and sig");
    macro_rules! check {
        ($variant:ident, $pk:ty, $sig:ty) => {{
            let owned;
            let pk = match parsed {
                Some(SimpleKey::$variant(pk)) => pk,
                _ => {
                    owned = <$pk>::from_bytes(pk).map_err(|_| key_error())?;
                    &owned
                }
            };
            check!(@verify pk, $sig)
        }};
        // ML-DSA-65 keys are never parsed in advance.
        (unparsed $pk:ty, $sig:ty) => {{
            let pk = &<$pk>::from_bytes(pk).map_err(|_| key_error())?;
            check!(@verify pk, $sig)
        }};
        (@verify $pk:ident, $sig:ty) => {{
            let pk = $pk;
            let sig = <$sig>::from_bytes(sig).map_err(|_| sig_error())?;
            if let Some(author) = author
                && let address = SuiAddress(blake2b(&[&[flag], pk.as_bytes()]))
                && address != *author
            {
                return Err(Error::new(SuiErrorKind::IncorrectSigner {
                    error: format!("Incorrect signer, expected {author}, got {address}"),
                }));
            }
            pk.verify(digest, &sig)
                .map_err(|e| invalid(format!("Fail to verify user sig {e}")))
        }};
    }
    match flag {
        0 => check!(Ed25519, Ed25519PublicKey, Ed25519Signature),
        1 => check!(Secp256k1, Secp256k1PublicKey, Secp256k1Signature),
        2 => check!(Secp256r1, Secp256r1PublicKey, Secp256r1Signature),
        9 => check!(Secp384r1, Secp384r1PublicKey, Secp384r1Signature),
        _ => check!(unparsed MLDSA65PublicKey, MLDSA65Signature),
    }
}

/// A simple signature's flag, signature and key.
fn simple_parts(bytes: &[u8]) -> (u8, &[u8], &[u8]) {
    let sig_len = match bytes[0] {
        7 => MLDSA65_SIG_LEN,
        9 => SECP384R1_SIG_LEN,
        _ => 64,
    };
    let (sig, pk) = bytes[1..].split_at(sig_len);
    (bytes[0], sig, pk)
}

/// `MultiSig::verify_claims`.
fn verify_multisig(
    m: &MultiSig<'_>,
    author: &SuiAddress,
    digest: &[u8; 32],
    verifier: &Verifier,
) -> Result<(), Error> {
    // Parsing validated the key set.
    if verifier.validate_zklogin_public_identifier {
        for (pk, _) in m.multisig_pk.pk_map {
            if let PublicKey::ZkLogin(id) = pk {
                validate_zklogin_identifier(id)?;
            }
        }
    }
    if multisig_address(m) != *author {
        return Err(invalid("Invalid address derived from pks"));
    }
    if !verifier.accept_zklogin_in_multisig
        && m.sigs
            .iter()
            .any(|s| matches!(s, CompressedSignature::ZkLogin(_)))
    {
        return Err(invalid("zkLogin sig not supported inside multisig"));
    }
    if !verifier.accept_passkey_in_multisig
        && m.sigs
            .iter()
            .any(|s| matches!(s, CompressedSignature::Passkey(_)))
    {
        return Err(invalid("Passkey sig not supported inside multisig"));
    }
    if !verifier.accept_mldsa65_in_multisig
        && m.multisig_pk
            .pk_map
            .iter()
            .any(|(k, _)| matches!(k, PublicKey::MLDSA65(_)))
    {
        return Err(invalid("ML-DSA-65 member not supported inside multisig"));
    }
    if !verifier.accept_secp384r1 && uses_secp384r1(m) {
        return Err(invalid("secp384r1 member not supported inside multisig"));
    }
    // zkLogin never accepts a Secp384r1 ephemeral key, whatever the
    // protocol allows. This checks signatures past the bitmap's set bits
    // too, which older binaries also fail to parse.
    let zklogin_with_secp384r1 = m.sigs.iter().any(|s| match s {
        CompressedSignature::ZkLogin(z) => {
            parse_nested_zklogin(z).is_ok_and(|zk| zk.user_signature[0] == 9)
        }
        _ => false,
    });
    if zklogin_with_secp384r1 {
        return Err(invalid(
            "zkLogin sig with a secp384r1 ephemeral key not supported inside multisig",
        ));
    }

    // Signatures pair with the bitmap's set bits in order. The reference
    // zips the two with `zip_debug_eq`, which in release stops at the
    // shorter: signatures past the set bits are ignored.
    let indices = (0..10u16).filter(|i| m.bitmap & (1 << i) != 0);
    let mut weight: u16 = 0;
    // Truncating is the reference's behavior.
    for (sig, i) in m.sigs.iter().zip(indices) {
        let Some((pk, w)) = m.multisig_pk.pk_map.get(usize::from(i)) else {
            return Err(invalid("Invalid public keys index"));
        };
        let (pk_flag, pk_bytes) = key_flag_and_bytes(pk);
        let scheme_matches = |flag| !verifier.additional_multisig_checks || pk_flag == flag;
        let sub_author = SuiAddress(blake2b(&[&[pk_flag], pk_bytes]));
        // The reference's `Invalid sig` text: the key as `flag || key` in
        // base64, its address, and why.
        let member = |why: &str| {
            use base64ct::Encoding as _;
            let mut key = Vec::with_capacity(1 + pk_bytes.len());
            key.push(pk_flag);
            key.extend_from_slice(pk_bytes);
            let key = base64ct::Base64::encode_string(&key);
            invalid(format!(
                "Invalid sig for pk={key} address={sub_author} error={why}"
            ))
        };
        let mismatch = || member("signature/pubkey type mismatch");
        let failed = |why: String| member(&format!("{why:?}"));
        let outcome = match sig {
            CompressedSignature::Ed25519(s) => {
                if !scheme_matches(0) {
                    return Err(mismatch());
                }
                verify_raw::<Ed25519PublicKey>("ed25519", pk_bytes, &s[..], digest)?
            }
            CompressedSignature::Secp256k1(s) => {
                if !scheme_matches(1) {
                    return Err(mismatch());
                }
                verify_raw::<Secp256k1PublicKey>("k1", pk_bytes, &s[..], digest)?
            }
            CompressedSignature::Secp256r1(s) => {
                if !scheme_matches(2) {
                    return Err(mismatch());
                }
                verify_raw::<Secp256r1PublicKey>("r1", pk_bytes, &s[..], digest)?
            }
            CompressedSignature::ZkLogin(z) => {
                if !scheme_matches(5) {
                    return Err(mismatch());
                }
                let zk = parse_nested_zklogin(z)?;
                verify_zklogin(&zk, &sub_author, digest, verifier).map_err(general)
            }
            CompressedSignature::MLDSA65(s) => {
                if !scheme_matches(7) {
                    return Err(mismatch());
                }
                verify_raw::<MLDSA65PublicKey>("mldsa65", pk_bytes, &s[..], digest)?
            }
            CompressedSignature::Secp384r1(s) => {
                if !scheme_matches(9) {
                    return Err(mismatch());
                }
                verify_raw::<Secp384r1PublicKey>("secp384r1", pk_bytes, &s[..], digest)?
            }
            // The reference checks no scheme here.
            CompressedSignature::Passkey(p) => {
                let p = parse_nested_passkey(p)?;
                verify_passkey(&p, &sub_author, digest).map_err(general)
            }
        };
        outcome.map_err(failed)?;
        weight += u16::from(*w);
    }
    if weight < m.multisig_pk.threshold {
        return Err(invalid(format!(
            "Insufficient weight={weight} threshold={}",
            m.multisig_pk.threshold
        )));
    }
    Ok(())
}

/// A member signature: the key and signature must parse (else an error)
/// and then verify (else why not, as fastcrypto says). `scheme` names it as
/// the reference's texts do.
fn verify_raw<P>(
    scheme: &str,
    pk: &[u8],
    sig: &[u8],
    digest: &[u8; 32],
) -> Result<Result<(), String>, Error>
where
    P: VerifyingKey + ToFromBytes,
    P::Sig: ToFromBytes,
{
    let pk = P::from_bytes(pk).map_err(|_| invalid(format!("Invalid {scheme} pk bytes")))?;
    let sig = P::Sig::from_bytes(sig)
        .map_err(|_| invalid(format!("Invalid {scheme} signature bytes")))?;
    Ok(pk.verify(digest, &sig).map_err(|e| e.to_string()))
}

/// A member authenticator's failure as the reference reports it: its error
/// displayed, inside fastcrypto's `GeneralError`.
fn general(e: Error) -> String {
    let why = match e.reason {
        SuiErrorKind::InvalidSignature { error } => format!("Signature is not valid: {error}"),
        SuiErrorKind::InvalidAddress => "Invalid address".to_owned(),
        SuiErrorKind::IncorrectSigner { error } => {
            format!("Value was not signed by the correct sender: {error}")
        }
        SuiErrorKind::KeyConversionError(error) => format!("Key Conversion Error: {error}"),
        reason => format!("{reason:?}"),
    };
    format!("General cryptographic error: {why}")
}

fn parse_nested_zklogin(bytes: &[u8]) -> Result<ZkLoginAuthenticator, Error> {
    match bytes.split_first() {
        Some((5, body)) => zklogin(body),
        _ => None,
    }
    .ok_or_else(|| invalid("Invalid zklogin authenticator bytes"))
}

fn parse_nested_passkey(bytes: &[u8]) -> Result<Passkey<'_>, Error> {
    match bytes.split_first() {
        Some((6, body)) => crate::signature::passkey(body),
        _ => None,
    }
    .ok_or_else(|| invalid("Invalid passkey authenticator bytes"))
}

/// `ZkLoginPublicIdentifier::validate`: `iss_len || iss || seed`, the issuer
/// UTF-8 and the seed at most 32 bytes.
fn validate_zklogin_identifier(id: &[u8]) -> Result<(), Error> {
    // As the reference's `MultiSig::verify_claims` wraps the error's text.
    let bad = |why: &str| {
        invalid(format!(
            "Invalid zkLogin pk in multisig: Signature is not valid: {why}"
        ))
    };
    let (&iss_len, rest) = id.split_first().ok_or_else(|| bad("invalid zklogin pk"))?;
    let iss = rest
        .get(..usize::from(iss_len))
        .ok_or_else(|| bad("invalid zklogin pk iss length"))?;
    std::str::from_utf8(iss).map_err(|e| bad(&format!("zkLogin pk issuer is not valid: {e}")))?;
    let seed = rest.len() - usize::from(iss_len);
    if seed > 32 {
        return Err(bad(&format!(
            "address seed must be at most 32 bytes, got {seed}"
        )));
    }
    Ok(())
}

/// `current + delta >= max_epoch >= current`.
fn zklogin_epoch(zk: &ZkLoginAuthenticator, epoch: u64, verifier: &Verifier) -> Result<(), Error> {
    if let Some(delta) = verifier.zklogin_max_epoch_upper_bound_delta
        && zk.max_epoch > epoch + delta
    {
        return Err(invalid(format!(
            "ZKLogin max epoch too large {}, current epoch {epoch}, max accepted: {}",
            zk.max_epoch,
            epoch + delta
        )));
    }
    if epoch > zk.max_epoch {
        return Err(invalid(format!(
            "ZKLogin expired at epoch {}, current epoch {epoch}",
            zk.max_epoch
        )));
    }
    Ok(())
}

/// `ZkLoginAuthenticator::verify_claims`, without the reference's cache of
/// verified proofs.
fn verify_zklogin(
    zk: &ZkLoginAuthenticator,
    author: &SuiAddress,
    digest: &[u8; 32],
    verifier: &Verifier,
) -> Result<(), Error> {
    if zklogin_address(&zk.inputs) != *author
        && (!verifier.verify_legacy_zklogin_address
            || zklogin_padded_address(&zk.inputs) != *author)
    {
        return Err(Error::new(SuiErrorKind::InvalidAddress));
    }
    if !verifier.supported_providers.is_empty() {
        let provider =
            OIDCProvider::from_iss(zk.inputs.get_iss()).map_err(|_| invalid("Unknown provider"))?;
        if !verifier.supported_providers.contains(&provider) {
            return Err(invalid(format!(
                "OIDC provider not supported: {}",
                zk.inputs.get_iss()
            )));
        }
    }
    // zkLogin is classical, so its ephemeral key is too.
    let unsupported = match zk.user_signature[0] {
        7 => Some("mldsa65"),
        9 => Some("secp384r1"),
        _ => None,
    };
    if let Some(scheme) = unsupported {
        return Err(invalid(format!(
            "zkLogin ephemeral signature scheme not supported: {scheme}"
        )));
    }
    verify_simple(&zk.user_signature, None, digest, None)?;

    let mut extended_pk = Vec::with_capacity(34);
    extended_pk.push(zk.user_signature[0]);
    extended_pk.extend_from_slice(&zk.user_signature[65..]);
    fastcrypto_zkp::bn254::zk_login_api::verify_zk_login_v1(
        &zk.inputs,
        zk.max_epoch,
        &extended_pk,
        &verifier.jwks,
        &verifier.zk_login_env,
    )
    .map_err(|e| invalid(format!("Signature is not valid: {e}")))
}

/// `PasskeyAuthenticator::verify_claims`.
fn verify_passkey(p: &Passkey<'_>, author: &SuiAddress, digest: &[u8; 32]) -> Result<(), Error> {
    if passkey_address(p) != *author {
        return Err(invalid("Invalid author"));
    }
    if p.challenge != *digest {
        return Err(invalid("Invalid challenge"));
    }
    let client_data_hash = Sha256::digest(p.client_data_json.as_bytes()).digest;
    let mut message = Vec::with_capacity(p.authenticator_data.len() + 32);
    message.extend_from_slice(p.authenticator_data);
    message.extend_from_slice(&client_data_hash);
    let pk = Secp256r1PublicKey::from_bytes(p.public_key).expect("checked when parsed");
    let sig = Secp256r1Signature::from_bytes(p.signature).expect("checked when parsed");
    pk.verify(&message, &sig)
        .map_err(|_| invalid("Fails to verify"))
}
