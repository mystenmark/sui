// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Voting on a peer's block: the reference's `SuiTxValidator::
//! verify_and_vote_batch`. A block whose transactions break a rule every
//! honest validator applies alike is invalid as a whole; otherwise each user
//! transaction gets this validator's vote, and the decoded transactions are
//! kept for the block's commit.

use std::sync::Arc;

use ::consensus::{Block, BlockRef, TransactionIndex};
use containers::Bump;
use messages::Message;
use messages::base::{ObjectId, SuiAddress};
use messages::build;
use messages::build::error::{SuiErrorKind, UserInputError};
use messages::consensus::{
    ConsensusTransaction, ConsensusTransactionKind, PlainTransactionWithClaims, TransactionClaim,
    TransactionDenyRules,
};
use messages::object::Owner;
use messages::transaction::TransactionExpiration;
use tokio::sync::oneshot;
use validation::consensus::Decoded;
use validation::inputs::{InputKind, input_objects};
use waiter::{Command, WaitBatch};
use workqueue::{Processor, Refusal, Refuse};

use crate::checks::{self, SignatureChecks, Signers, VerifiedTransaction};
use crate::consensus::cache::{BlockEntries, CachedTransaction, ConsensusTxCache};
use crate::consensus::decode::{checkpoint_signature, claimed_immutable};
use crate::consensus::execution_time::duration;
use crate::consensus::status::ConsensusTxStatusCache;
use crate::epoch::EpochState;
use crate::pipeline::items::{AliasVersions, BuiltWaitItem, BuiltWaits};
use crate::pipeline::keys::CheckpointBuilt;

/// The reference's `dkg_v1::DKG_MESSAGES_MAX_SIZE`.
const DKG_MESSAGES_MAX_SIZE: usize = 400_000;

/// The reference's `TransactionDenyRules::MAX_SHARE_ENTRIES`,
/// `MAX_ZKLOGIN_PROVIDER_LENGTH` and `MAX_SHARE_SERIALIZED_BYTES`.
const MAX_SHARE_ENTRIES: usize = 5_000;
const MAX_ZKLOGIN_PROVIDER_LENGTH: usize = 256;
const MAX_SHARE_SERIALIZED_BYTES: usize = 200 * 1024;

/// A block's verdict: the indices of the transactions this validator votes
/// to reject, or why the block is invalid.
pub type Verdict = Result<Vec<TransactionIndex>, InvalidBlock>;

/// A block to vote on, from the epoch's consensus.
pub struct VoteRequest {
    pub block: Block,
    pub reply: oneshot::Sender<Verdict>,
}

/// Why a block is invalid: the first offending transaction and the rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidBlock {
    pub index: usize,
    pub reason: String,
}

/// A full queue leaves the block unvoted, as if the voter were slow.
impl Refuse for VoteRequest {
    fn refuse(self, _: Refusal) {}
}

/// Votes on blocks against the store, filling the cache of decoded
/// transactions.
///
/// Inward: consensus (black box): `VoteRequest`.
/// Outward:
/// - consensus: the verdict, through the request's reply;
/// - the status cache: why each rejected transaction was, once wired;
/// - built waiter, wait for: each checkpoint signature in a valid block,
///   keyed by `CheckpointBuilt(seq)`, once routed. Ahead of its commit, for
///   latency; the commit decoder routes it again, as a commit can arrive
///   without its blocks being voted on.
///
/// Reads: the object store. Writes: the decoded-transaction cache.
pub struct BlockVoter {
    epoch: Arc<EpochState>,
    store: Arc<store::Store>,
    cache: Arc<ConsensusTxCache>,
    signatures: SignatureChecks,
    checkpoint_signatures: Option<BuiltWaits>,
    statuses: Option<Arc<ConsensusTxStatusCache>>,
}

impl BlockVoter {
    pub fn new(
        epoch: Arc<EpochState>,
        store: Arc<store::Store>,
        cache: Arc<ConsensusTxCache>,
    ) -> BlockVoter {
        BlockVoter {
            signatures: SignatureChecks::new(epoch.clone(), store.clone(), checks::GENERATION),
            epoch,
            store,
            cache,
            checkpoint_signatures: None,
            statuses: None,
        }
    }

    /// Records why each rejected transaction was, for its submitter.
    #[must_use]
    pub fn with_statuses(mut self, statuses: Arc<ConsensusTxStatusCache>) -> BlockVoter {
        self.statuses = Some(statuses);
        self
    }

    /// Routes the checkpoint signatures of valid blocks to the summary
    /// waiter.
    #[must_use]
    pub fn with_signatures(mut self, signatures: BuiltWaits) -> BlockVoter {
        self.checkpoint_signatures = Some(signatures);
        self
    }

    /// Votes on `block`: `verify_and_vote_batch`. A valid block's decoded
    /// transactions are cached.
    pub fn vote(&mut self, block: Block, bump: &Bump) -> Verdict {
        let epoch = &self.epoch.clone();
        let Block {
            reference,
            transactions,
        } = block;

        // 1. Decode every transaction, as sui decodes it; one that does not
        //    decode invalidates the block.
        let mut decoded = containers::Vec::with_capacity_in(transactions.len(), bump);
        let mut facts = containers::Vec::with_capacity_in(transactions.len(), bump);
        for (index, bytes) in transactions.into_iter().enumerate() {
            let undecodable = |reason: String| InvalidBlock {
                index,
                reason: format!("undecodable: {reason}"),
            };
            let transaction = Message::<ConsensusTransaction<'static>>::parse(bytes)
                .map_err(|(e, _)| undecodable(format!("{e:?}")))?;
            let fact = validation::consensus::decode_checks(transaction.get(), bump)
                .map_err(|e| undecodable(format!("{e:?}")))?;
            decoded.push(transaction);
            facts.push(fact);
        }

        // 2. The rules every honest validator applies to the block alike.
        validate_transactions(epoch, &reference, &decoded, &facts, bump)?;
        self.route_signatures(&decoded);

        // 3. A vote on each user transaction; other kinds are accepted.
        //    First the validity checks, then the signatures, the block's in
        //    one batch, then the rest of `vote_transaction`.
        let mut rejects = containers::Vec::new_in(bump);
        let mut entries: BlockEntries = (0..decoded.len()).map(|_| None).collect();
        let mut valid = containers::Vec::new_in(bump);
        let mut pending = containers::Vec::new_in(bump);
        for (index, transaction) in decoded.into_iter().enumerate() {
            let ConsensusTransactionKind::UserTransactionV2(user) = transaction.get().kind() else {
                continue;
            };
            let claims = Claims::of(user).copied(bump);
            let transaction = transaction
                .into_user_transaction()
                .expect("a user transaction");
            match checks::validate_one(transaction, &epoch.context(), bump) {
                Ok(transaction) => {
                    valid.push(transaction);
                    pending.push((index, claims));
                }
                Err(e) => rejects.push((index as TransactionIndex, e.reason)),
            }
        }
        let verified = self.signatures.verify_batch(valid, bump);
        for (i, verified) in verified.into_iter().enumerate() {
            let (index, claims) = &pending[i];
            match verified {
                Ok((transaction, signers)) => {
                    if let Err(reason) =
                        self.vote_verified(epoch, &transaction, signers, claims, bump)
                    {
                        rejects.push((*index as TransactionIndex, reason));
                    }
                    entries[*index] = Some(CachedTransaction::new(
                        transaction,
                        &claims.immutable,
                        claims.aliases.clone(),
                        bump,
                    ));
                }
                Err(e) => rejects.push((*index as TransactionIndex, e.reason)),
            }
        }
        rejects.sort_unstable_by_key(|(index, _)| *index);
        let indices = rejects.iter().map(|(index, _)| *index).collect();
        if let Some(statuses) = &self.statuses {
            statuses.set_reasons(
                rejects
                    .into_iter()
                    .map(|(index, reason)| (reference, index, reason)),
            );
        }

        // 4. Keep the decoded transactions for the block's commit.
        self.cache.insert(reference, entries);
        Ok(indices)
    }

    fn route_signatures(&self, transactions: &[Message<ConsensusTransaction<'static>>]) {
        let Some(queue) = &self.checkpoint_signatures else {
            return;
        };
        let mut batch = WaitBatch::new();
        for signature in transactions.iter().filter_map(checkpoint_signature) {
            let key = CheckpointBuilt(signature.seq);
            batch.push(BuiltWaitItem::Signature(signature), [key]);
        }
        if batch.is_empty() {
            return;
        }
        queue.push(Command::Wait(batch), "built waiter");
    }

    /// The checks after signatures: the alias claim, then
    /// `handle_vote_transaction`, then the immutable-object claim.
    fn vote_verified(
        &mut self,
        epoch: &EpochState,
        transaction: &VerifiedTransaction,
        signers: Signers,
        claims: &CopiedClaims<'_>,
        bump: &Bump,
    ) -> Result<(), SuiErrorKind> {
        let missing_claim = || SuiErrorKind::InvalidRequest("missing address alias claim".into());
        if epoch.params.config.address_aliases() {
            // The claim must name the aliases signatures verified with now.
            let matches = if epoch.params.config.fix_checkpoint_signature_mapping() {
                let claimed = claims.aliases_v2.as_ref().ok_or_else(missing_claim)?;
                claimed.matches(signers.aliases_v2())
            } else {
                let claimed = claims.aliases_v1.as_ref().ok_or_else(missing_claim)?;
                claimed.matches(signers.aliases_v1(&transaction.get().0))
            };
            if !matches {
                return Err(SuiErrorKind::AliasesChanged);
            }
        }

        // `handle_vote_transaction`: an executed transaction's inputs are
        // not checked. Its immutable claim still is, as the reference's: the
        // claim decides what the commit handler locks.
        if self
            .store
            .executed_effects(transaction.get().0.digest())
            .expect("the store reads")
            .is_none()
        {
            checks::inputs_pass(epoch, &self.store, transaction, bump).map_err(|e| e.reason)?;
        }
        if !claims.immutable.is_empty() {
            verify_immutable_object_claims(&self.store, transaction, &claims.immutable, bump)?;
        }
        Ok(())
    }
}

impl Processor for BlockVoter {
    type Input = VoteRequest;
    type Output = ();

    fn process(&mut self, request: VoteRequest, bump: &mut Bump) -> Option<()> {
        let VoteRequest { block, reply } = request;
        let verdict = self.vote(block, bump);
        // Consensus may have stopped waiting; nothing to do then.
        let _ = reply.send(verdict);
        None
    }
}

/// A user transaction's claims, each the first of its kind, as the
/// reference's `TransactionWithClaims` accessors find them.
struct Claims<'a> {
    aliases_v2: Option<&'a [(u8, Option<u64>)]>,
    aliases_v1: Option<&'a [(&'a messages::base::SuiAddress, Option<u64>)]>,
    immutable: &'a [ObjectId],
}

impl<'a> Claims<'a> {
    fn of(user: &PlainTransactionWithClaims<'a>) -> Claims<'a> {
        let claims = user.claims();
        Claims {
            aliases_v2: claims.iter().find_map(|c| match c {
                TransactionClaim::AddressAliasesV2(a) => Some(*a),
                _ => None,
            }),
            aliases_v1: claims.iter().find_map(|c| match c {
                TransactionClaim::AddressAliases(a) => Some(*a),
                _ => None,
            }),
            immutable: claimed_immutable(claims),
        }
    }
}

impl Claims<'_> {
    /// The claims voting reads, copied out of the consensus transaction so
    /// that its transaction can take over its buffers.
    fn copied<'b>(&self, bump: &'b Bump) -> CopiedClaims<'b> {
        let mut immutable = containers::Vec::with_capacity_in(self.immutable.len(), bump);
        immutable.extend_from_slice(self.immutable);
        CopiedClaims {
            aliases: self.aliases_v2.map(<[_]>::to_vec),
            aliases_v2: self.aliases_v2.map(|a| ShortList::of(a.iter().copied())),
            aliases_v1: self
                .aliases_v1
                .map(|a| ShortList::of(a.iter().map(|(s, v)| (**s, *v)))),
            immutable,
        }
    }
}

/// `Claims`, owned.
struct CopiedClaims<'b> {
    /// The aliases claim (V2), whole, for the commit handler.
    aliases: Option<AliasVersions>,
    aliases_v2: Option<ShortList<(u8, Option<u64>)>>,
    aliases_v1: Option<ShortList<(SuiAddress, Option<u64>)>>,
    immutable: containers::Vec<'b, ObjectId>,
}

/// A list kept only as far as it can match a transaction's signers (a
/// sender and a sponsor): its first two entries and its length.
struct ShortList<T> {
    len: usize,
    items: [Option<T>; 2],
}

impl<T: Copy + PartialEq> ShortList<T> {
    fn of(mut items: impl ExactSizeIterator<Item = T>) -> ShortList<T> {
        ShortList {
            len: items.len(),
            items: [items.next(), items.next()],
        }
    }

    /// Whether the list is exactly `expected`.
    fn matches(&self, expected: impl Iterator<Item = T>) -> bool {
        let mut n = 0;
        for item in expected {
            if self.items.get(n).copied().flatten() != Some(item) {
                return false;
            }
            n += 1;
        }
        n == self.len
    }
}

/// `validate_transactions`: the block's transactions break no rule that
/// makes the block invalid. Checkpoint signatures are not verified: there is
/// no committee to verify them against yet. `facts` holds what decoding
/// found in each transaction.
fn validate_transactions(
    epoch: &EpochState,
    block: &BlockRef,
    transactions: &[Message<ConsensusTransaction<'static>>],
    facts: &[Decoded],
    bump: &Bump,
) -> Result<(), InvalidBlock> {
    let config = &epoch.params.config;
    for (index, (transaction, decoded)) in transactions.iter().zip(facts).enumerate() {
        let invalid = |reason: &str| {
            Err(InvalidBlock {
                index,
                reason: reason.to_owned(),
            })
        };
        match transaction.get().kind() {
            ConsensusTransactionKind::CertifiedTransaction(_) => {
                return invalid(
                    "CertifiedTransaction cannot be used when preconsensus locking is disabled",
                );
            }
            ConsensusTransactionKind::CheckpointSignature(_) => {
                return invalid("CheckpointSignature V1 is no longer supported");
            }
            ConsensusTransactionKind::CheckpointSignatureV2(_)
            | ConsensusTransactionKind::EndOfPublish(_)
            | ConsensusTransactionKind::NewJwkFetched(_)
            | ConsensusTransactionKind::CapabilityNotificationV2(_) => {}
            ConsensusTransactionKind::RandomnessDkgMessage(dkg)
            | ConsensusTransactionKind::RandomnessDkgConfirmation(dkg) => {
                if dkg.byte_len() > DKG_MESSAGES_MAX_SIZE {
                    return invalid("DKG message too large");
                }
            }
            ConsensusTransactionKind::CapabilityNotification(_) => {
                return invalid("CapabilityNotification V1 is no longer supported");
            }
            ConsensusTransactionKind::RandomnessStateUpdate { .. } => {
                return invalid("RandomnessStateUpdate is no longer supported");
            }
            ConsensusTransactionKind::UserTransaction(_) => {
                return invalid(
                    "UserTransaction cannot be used when preconsensus locking is disabled",
                );
            }
            ConsensusTransactionKind::UserTransactionV2(user) => {
                let claims = Claims::of(user);
                if config.address_aliases() {
                    let has_aliases = if config.fix_checkpoint_signature_mapping() {
                        claims.aliases_v2.is_some()
                    } else {
                        claims.aliases_v1.is_some()
                    };
                    if !has_aliases {
                        return invalid("UserTransactionV2 must contain an aliases claim");
                    }
                }
                if let Some(aliases) = claims.aliases_v2 {
                    let signatures = user.transaction().0.tx_signatures().len();
                    if aliases.iter().any(|(i, _)| usize::from(*i) >= signatures) {
                        return invalid("UserTransactionV2 alias names a signature it lacks");
                    }
                }
                // Older binaries cannot decode Secp384r1 and reject the
                // block, so until the flag is on every validator does.
                if !config.secp384r1_auth() && decoded.uses_secp384r1 {
                    return invalid("UserTransactionV2 uses secp384r1");
                }
                // Proposing a transaction from outside its allowed proposers
                // is byzantine, so it invalidates the block.
                if config.allowed_proposers()
                    && !is_allowed_proposer(
                        user.transaction().0.data().expiration(),
                        block.author,
                        epoch.params.epoch,
                    )
                {
                    return invalid("proposer not allowed");
                }
            }
            ConsensusTransactionKind::ExecutionTimeObservation(observation) => {
                if observation.estimate_count() > config.max_programmable_tx_commands() as usize {
                    return invalid("ExecutionTimeObservation contains too many estimates");
                }
                // The reference cannot deserialize such a duration.
                if observation
                    .estimates
                    .iter()
                    .any(|(_, d)| duration(*d).is_none())
                {
                    return invalid("ExecutionTimeObservation duration overflows");
                }
            }
            ConsensusTransactionKind::UpdateTransactionDenyConfig(update) => {
                if !config.share_transaction_deny_config_in_consensus() {
                    return invalid(
                        "UpdateTransactionDenyConfig is not supported by the protocol version",
                    );
                }
                if update.version == 2 && !config.share_transaction_deny_config_v2() {
                    return invalid(
                        "SharedTransactionDenyConfig::V2 is not supported by the protocol version",
                    );
                }
                if let Some(rules) = &update.rules
                    && let Err(e) = check_share_limits(rules, update.version == 2, bump)
                {
                    return invalid(&e);
                }
            }
        }
    }
    Ok(())
}

/// `TransactionExpiration::is_allowed_proposer`: an allowed-proposer set for
/// another epoch is ignored. The set is strictly increasing, so the search
/// stops once it passes `proposer`; an unsorted set (which validity checks
/// reject) reads as a miss.
fn is_allowed_proposer(expiration: &TransactionExpiration<'_>, proposer: u32, epoch: u64) -> bool {
    match expiration {
        TransactionExpiration::Validity(_, Some(allowed)) if allowed.epoch == epoch => allowed
            .proposers
            .iter()
            .map(|p| p.get())
            .find(|p| *p >= proposer)
            .is_some_and(|p| p == proposer),
        _ => true,
    }
}

/// The check is `TransactionDenyRules::check_share_limits` for V2 rules and
/// `TransactionDenyRulesV1::check_share_limits` otherwise, over the rules as
/// the reference holds them. Its lists are sets, so repeats count once, in
/// the entry count and in the encoded size alike.
fn check_share_limits(
    rules: &TransactionDenyRules<'_>,
    update_is_v2: bool,
    bump: &Bump,
) -> Result<(), String> {
    fn distinct<'b, T: Ord + Copy>(items: &[T], bump: &'b Bump) -> containers::Vec<'b, T> {
        let mut sorted = containers::Vec::with_capacity_in(items.len(), bump);
        sorted.extend_from_slice(items);
        sorted.sort_unstable();
        sorted.dedup();
        sorted
    }
    fn uleb128_len(n: usize) -> usize {
        let bits = usize::BITS - n.max(1).leading_zeros();
        bits.div_ceil(7) as usize
    }
    let objects = distinct(rules.object_deny_list, bump);
    let packages = distinct(rules.package_deny_list, bump);
    let addresses = distinct(rules.address_deny_list, bump);
    let providers = distinct(rules.zklogin_disabled_providers, bump);
    // V1 rules have no schemes, and their size and count are those of their own encoding.
    let schemes = distinct(rules.denied_signature_schemes, bump);

    let entries =
        objects.len() + packages.len() + addresses.len() + providers.len() + schemes.len();
    if entries > MAX_SHARE_ENTRIES {
        return Err(format!(
            "rules entry count {entries} exceeds limit ({MAX_SHARE_ENTRIES})"
        ));
    }
    if let Some(p) = providers
        .iter()
        .find(|p| p.len() > MAX_ZKLOGIN_PROVIDER_LENGTH)
    {
        return Err(format!(
            "zklogin provider name too long: {} bytes (max {MAX_ZKLOGIN_PROVIDER_LENGTH})",
            p.len()
        ));
    }
    let ids = |n: usize| uleb128_len(n) + 32 * n;
    let size = ids(objects.len())
        + ids(packages.len())
        + ids(addresses.len())
        + 7
        + uleb128_len(providers.len())
        + providers
            .iter()
            .map(|p| uleb128_len(p.len()) + p.len())
            .sum::<usize>()
        + if update_is_v2 {
            uleb128_len(schemes.len()) + schemes.len()
        } else {
            0
        };
    if size > MAX_SHARE_SERIALIZED_BYTES {
        return Err(format!(
            "rules serialized size {size} bytes exceeds limit ({MAX_SHARE_SERIALIZED_BYTES})"
        ));
    }
    Ok(())
}

/// `verify_immutable_object_claims`: the claimed ids are exactly the owned
/// inputs that are immutable, each input still live at its given reference.
fn verify_immutable_object_claims(
    store: &store::Store,
    transaction: &VerifiedTransaction,
    claimed_ids: &[ObjectId],
    bump: &Bump,
) -> Result<(), SuiErrorKind> {
    let inputs = input_objects(transaction.get().0.data(), bump).map_err(|e| e.reason)?;
    let mut owned: containers::Vec<'_, messages::base::ObjectRef> = containers::Vec::new_in(bump);
    owned.extend(inputs.iter().filter_map(|kind| match kind {
        InputKind::ImmOrOwned(r) => Some(*r),
        _ => None,
    }));
    if let Some(id) = claimed_ids
        .iter()
        .find(|id| !owned.iter().any(|r| r.id == **id))
    {
        return Err(SuiErrorKind::ImmutableObjectClaimNotFoundInInput {
            object_id: id.into(),
        });
    }
    let mut immutable = containers::Vec::new_in(bump);
    for input in &owned {
        let Some(object) = store.live_object(&input.id).expect("the store reads") else {
            return Err(UserInputError::ObjectNotFound {
                object_id: (&input.id).into(),
                version: Some(build::base::SequenceNumber(input.version.get())),
            }
            .into());
        };
        let object = object.get();
        if object.version() != input.version.get() || object.digest() != input.digest {
            return Err(UserInputError::ObjectVersionUnavailableForConsumption {
                provided_obj_ref: input.into(),
                current_version: build::base::SequenceNumber(object.version()),
            }
            .into());
        }
        if matches!(object.owner, Owner::Immutable) {
            immutable.push(input.id);
        }
    }
    let mut claimed = containers::Vec::with_capacity_in(claimed_ids.len(), bump);
    claimed.extend_from_slice(claimed_ids);
    claimed.sort_unstable();
    claimed.dedup();
    immutable.sort_unstable();
    immutable.dedup();
    // The first of each difference, in id order, as the reference's sets.
    if let Some(id) = claimed.iter().find(|id| !immutable.contains(id)) {
        let input = owned
            .iter()
            .find(|r| r.id == *id)
            .expect("claims are inputs");
        return Err(SuiErrorKind::InvalidImmutableObjectClaim {
            claimed_object_id: id.into(),
            found_object_ref: input.into(),
        });
    }
    if let Some(id) = immutable.iter().find(|id| !claimed.contains(id)) {
        return Err(SuiErrorKind::ImmutableObjectNotClaimed {
            object_id: id.into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sui_types::transaction_deny_rules::{
        DeniedSignatureScheme, TransactionDenyRules as Reference, TransactionDenyRulesV1,
    };

    use super::*;

    /// The rules have `count` providers of the longest length, one of `pad`
    /// bytes, and `schemes` signature schemes.
    fn reference(count: usize, pad: usize, schemes: u8) -> Reference {
        let mut providers: BTreeSet<String> = (0..count)
            .map(|i| {
                format!(
                    "{i:0>width$}",
                    width = Reference::MAX_ZKLOGIN_PROVIDER_LENGTH
                )
            })
            .collect();
        providers.insert("p".repeat(pad));
        Reference {
            zklogin_disabled_providers: providers,
            denied_signature_schemes: (0..schemes)
                .map(|flag| format!("unknown({flag:#04x})").parse().unwrap())
                .collect(),
            ..Reference::default()
        }
    }

    /// `verdict` returns anchovy's verdict on `rules`, as V2's or V1's, with
    /// every scheme listed twice.
    fn verdict(rules: &Reference, v2: bool) -> bool {
        let providers: Vec<&str> = rules
            .zklogin_disabled_providers
            .iter()
            .map(String::as_str)
            .collect();
        let schemes: Vec<u8> = rules
            .denied_signature_schemes
            .iter()
            .flat_map(|s: &DeniedSignatureScheme| [bcs::to_bytes(s).unwrap()[0]; 2])
            .collect();
        let rules = TransactionDenyRules {
            object_deny_list: &[],
            package_deny_list: &[],
            address_deny_list: &[],
            package_publish_disabled: false,
            package_upgrade_disabled: false,
            shared_object_disabled: false,
            user_transaction_disabled: false,
            gasless_disabled: false,
            receiving_objects_disabled: false,
            zklogin_sig_disabled: false,
            zklogin_disabled_providers: &providers,
            denied_signature_schemes: if v2 { &schemes } else { &[] },
        };
        check_share_limits(&rules, v2, &Bump::default()).is_ok()
    }

    #[test]
    fn share_limits_match_the_reference_s_at_the_size_limit() {
        let mut outcomes = BTreeSet::new();
        for schemes in 0..4 {
            for pad in 150..=256 {
                let rules = reference(793, pad, schemes);
                let expected = rules.check_share_limits().is_ok();
                assert_eq!(verdict(&rules, true), expected, "V2 {pad} {schemes}");
                outcomes.insert(expected);
                if schemes == 0 {
                    let v1 = TransactionDenyRulesV1 {
                        zklogin_disabled_providers: rules.zklogin_disabled_providers.clone(),
                        ..Default::default()
                    };
                    let expected = v1.check_share_limits().is_ok();
                    assert_eq!(verdict(&rules, false), expected, "V1 {pad}");
                }
            }
        }
        assert_eq!(outcomes.len(), 2, "the cases straddle the limit");
    }

    #[test]
    fn share_limits_count_schemes_as_entries_as_the_reference_does() {
        let mut outcomes = BTreeSet::new();
        for schemes in 0..4 {
            for count in 4990..5000 {
                let mut rules = reference(0, 1, schemes);
                rules.zklogin_disabled_providers = (0..count).map(|i| i.to_string()).collect();
                let expected = rules.check_share_limits().is_ok();
                assert_eq!(verdict(&rules, true), expected, "{count} {schemes}");
                outcomes.insert(expected);
            }
        }
        assert_eq!(outcomes.len(), 2, "the cases straddle the limit");
    }
}
