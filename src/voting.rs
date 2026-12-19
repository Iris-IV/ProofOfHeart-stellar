use soroban_sdk::{Address, Env};

use crate::errors::Error;
use crate::lifecycle::{require_not_paused, transition, CampaignState};
use crate::storage::{
    bump_campaign, bump_instance_ttl, bump_votes, extend_ttl, get_approval_threshold_bps,
    get_approve_votes, get_approve_weight, get_category_voting_threshold_bps, get_contribution,
    get_donor_total_contributed, get_has_voted, get_min_votes_quorum, get_min_voting_balance,
    get_reject_votes, get_reject_weight, get_vote_delegate, get_vote_snapshot_ledger,
    increment_verified_campaign_count, remove_vote_delegate, set_approval_threshold_bps,
    set_approve_votes, set_approve_weight, set_campaign, set_has_voted, set_min_votes_quorum,
    set_reject_votes, set_reject_weight, set_vote_delegate, set_vote_snapshot_ledger,
    set_voter_balance_snapshot,
};
use crate::{get_campaign_or_error, require_active_campaign, require_unverified_campaign};

/// Default minimum number of votes required to reach quorum.
pub const DEFAULT_MIN_VOTES_QUORUM: u32 = 3;

/// Maximum allowed minimum votes quorum to prevent governance lock.
pub const MAX_VOTES_QUORUM: u32 = 1000;

/// Default approval threshold in basis points (60%).
pub const DEFAULT_APPROVAL_THRESHOLD_BPS: u32 = 6000;

/// Minimum allowed approval threshold in basis points (10%).
/// Prevents governance misconfiguration where near-zero threshold bypasses community review.
pub const MIN_APPROVAL_THRESHOLD_BPS: u32 = 1000;

/// Resolves the approval threshold that actually applies to `category`:
/// the per-category override if the admin has set one (#536), otherwise the
/// global configured default.
#[inline]
pub(crate) fn effective_approval_threshold_bps(env: &Env, category: crate::types::Category) -> u32 {
    get_category_voting_threshold_bps(env, category)
        .unwrap_or_else(|| get_approval_threshold_bps(env, DEFAULT_APPROVAL_THRESHOLD_BPS))
}

/// Calculates the approval percentage in basis points from vote counts.
///
/// Kept as a count-based reporting helper; on-chain verification now uses the
/// weighted tally via [`calculate_weighted_approval_bps`]. Returns `0` when
/// there are no total votes to divide by.
#[inline]
#[allow(dead_code)]
pub fn calculate_approval_bps(approve_votes: u32, total_votes: u32) -> u32 {
    if total_votes > 0 {
        ((approve_votes as u64)
            .checked_mul(crate::BPS_DENOMINATOR as u64)
            .and_then(|n| n.checked_div(total_votes as u64))
            .unwrap_or(0)) as u32
    } else {
        0
    }
}

/// Computes the approval share in basis points from weighted tallies.
///
/// Returns `0` when no weight has been counted; traps with `Overflow` only if
/// the `approve_weight * 10_000` multiplication itself overflows.
fn calculate_weighted_approval_bps(
    approve_weight: i128,
    total_weight: i128,
) -> Result<i128, Error> {
    let approve_weight = approve_weight.max(0);
    let total_weight = total_weight.max(0);
    if total_weight <= 0 {
        return Ok(0);
    }
    approve_weight
        .checked_mul(crate::BPS_DENOMINATOR as i128)
        .and_then(|n| n.checked_div(total_weight))
        .ok_or(Error::Overflow)
}

/// Computes a voter's weight from platform-token balance plus contribution
/// history (#1054).
///
/// Weight = `token_balance + history` (saturating, negatives clamped).
/// Donors with no history keep exactly their token balance. The "history"
/// component is the *net* (refund-adjusted) contribution total, so a full
/// refund restores the pre-contribution weight.
#[inline]
pub fn calculate_dynamic_weight(token_balance: i128, history: i128) -> i128 {
    token_balance.max(0).saturating_add(history.max(0))
}

/// Returns the contribution-history component of a voter's weight (#1054).
///
/// `DonorTotalContributed` is the cumulative, refund-adjusted total across
/// every campaign. `get_contribution` is the current (unrefunded) amount for
/// this campaign; taking `max` of the two keeps pre-#1054 contributions
/// visible while ensuring a full refund returns the history to zero.
#[inline]
pub fn voting_history(env: &Env, campaign_id: u32, voter: &Address) -> i128 {
    get_contribution(env, campaign_id, voter).max(get_donor_total_contributed(env, voter))
}

/// Returns a voter's dynamic weight for a campaign (#1054).
///
/// The weight is `balance + voting_history`, computed from the platform token
/// (never the campaign's own currency, #784). Pure reader, never traps.
pub fn get_dynamic_voting_weight(env: &Env, campaign_id: u32, voter: &Address) -> i128 {
    let balance = crate::lifecycle::token_client(env).balance(voter);
    calculate_dynamic_weight(balance, voting_history(env, campaign_id, voter))
}

/// Records the eligibility snapshot for `voter` immediately before their vote
/// is added to the tally (#967).
///
/// The first vote pins the campaign's `VoteSnapshotLedger`; every voter's
/// platform-token balance is then stored together with the ledger height it
/// was observed at. The weight counted for the vote is derived from this
/// snapshotted balance, making the approval share auditable and immutable to
/// later balance transfers (#967, #1054).
fn record_vote_snapshot(env: &Env, campaign_id: u32, voter: &Address, balance: i128) {
    let ledger = env.ledger().sequence();
    if get_vote_snapshot_ledger(env, campaign_id).is_none() {
        set_vote_snapshot_ledger(env, campaign_id, ledger);
    }
    set_voter_balance_snapshot(env, campaign_id, voter, balance, ledger);
}

/// Shared tally path for `cast_vote` and `cast_delegated_vote` (#1555).
///
/// Validates that the campaign accepts votes and that `voter` is eligible and
/// has not voted yet, snapshots their balance (#967), updates the approve or
/// reject counters, and marks them as having voted. Authorization and event
/// emission stay with the callers because they differ between the two paths.
///
/// The address may vote at most once, but the vote is weighted: the weight is
/// the voter's dynamic weight (`balance + net contribution history`, #1054)
/// computed from the balance snapshotted at this ledger. Freezing the weight
/// into the aggregate tally at vote time makes it immutable to later balance
/// transfers (#967). Vote counts still advance by one so `min_votes_quorum`
/// keeps measuring distinct participants.
///
/// # Errors
/// * `CampaignNotFound`, `CampaignNotActive`, `DeadlinePassed`,
///   `CampaignAlreadyVerified` - the campaign cannot take votes.
/// * `NotAuthorized` - the campaign creator cannot vote on their own campaign.
/// * `NotTokenHolder` - `voter` holds no platform tokens or is below the minimum.
/// * `AlreadyVoted` - `voter` has already voted on this campaign.
/// * `Overflow` - a counter would overflow.
///
/// Returns the weight that was actually added to the tally, for the caller to
/// report in its event payload.
fn record_vote(env: &Env, campaign_id: u32, voter: &Address, approve: bool) -> Result<i128, Error> {
    let campaign = get_campaign_or_error(env, campaign_id)?;
    // The creator cannot influence verification either directly or through a
    // delegated voter record; both entry points share this tally path.
    if voter == &campaign.creator {
        return Err(Error::NotAuthorized);
    }
    if campaign.funds_withdrawn() {
        return Err(Error::CampaignNotActive);
    }
    require_active_campaign(&campaign)?;
    if env.ledger().timestamp() > campaign.deadline {
        return Err(Error::DeadlinePassed);
    }
    require_unverified_campaign(&campaign)?;

    // Deliberately the platform token, not the campaign's own currency (#784).
    // Voting weight is a platform-wide stake: measuring it in whatever asset a
    // campaign happens to be denominated in would let a creator pick an
    // obscure token and hand voting rights to whoever holds it.
    let balance = crate::lifecycle::token_client(env).balance(voter);
    if balance <= 0 {
        return Err(Error::NotTokenHolder);
    }

    let min_voting_balance = get_min_voting_balance(env);
    if balance < min_voting_balance {
        return Err(Error::NotTokenHolder);
    }

    if get_has_voted(env, campaign_id, voter) {
        extend_ttl(env, campaign_id, voter);
        return Err(Error::AlreadyVoted);
    }

    // #967: snapshot the voter's balance at this ledger height before the
    // tally is mutated.
    record_vote_snapshot(env, campaign_id, voter, balance);

    // Weight is derived from the same balance just snapshotted, so later
    // transfers (including flash-loan repayment) cannot change what this vote
    // counted. Eligibility above guarantees `balance > 0`, hence weight > 0.
    let weight = calculate_dynamic_weight(balance, voting_history(env, campaign_id, voter));

    if approve {
        let new_count = get_approve_votes(env, campaign_id)
            .checked_add(1)
            .ok_or(Error::Overflow)?;
        set_approve_votes(env, campaign_id, new_count);
        let new_weight = get_approve_weight(env, campaign_id)
            .checked_add(weight)
            .ok_or(Error::Overflow)?;
        set_approve_weight(env, campaign_id, new_weight);
    } else {
        let new_count = get_reject_votes(env, campaign_id)
            .checked_add(1)
            .ok_or(Error::Overflow)?;
        set_reject_votes(env, campaign_id, new_count);
        let new_weight = get_reject_weight(env, campaign_id)
            .checked_add(weight)
            .ok_or(Error::Overflow)?;
        set_reject_weight(env, campaign_id, new_weight);
    }

    set_has_voted(env, campaign_id, voter);
    extend_ttl(env, campaign_id, voter);
    Ok(weight)
}

/// Updates the community voting parameters.
///
/// # Errors
/// * `NotAuthorized` - Caller is not the stored admin.
/// * `ValidationFailed` - Quorum or threshold values are out of range.
pub fn set_params(
    env: &Env,
    min_votes_quorum: u32,
    approval_threshold_bps: u32,
) -> Result<(), Error> {
    // Authorization is enforced by `admin::set_voting_params` before this
    // helper is reached; adding a second `require_auth` here would duplicate
    // the auth root in the same frame (#965 audit).
    if min_votes_quorum == 0
        || min_votes_quorum > MAX_VOTES_QUORUM
        || !(MIN_APPROVAL_THRESHOLD_BPS..=crate::BPS_DENOMINATOR).contains(&approval_threshold_bps)
    {
        return Err(Error::ValidationFailed);
    }
    set_min_votes_quorum(env, min_votes_quorum);
    set_approval_threshold_bps(env, approval_threshold_bps);
    Ok(())
}

/// Records a weighted vote (approve or reject) from a token-holding voter.
///
/// One address may vote at most once (#469), but the vote counts for the
/// voter's dynamic weight (`balance + net contribution history`, #1054). The
/// weight is snapshotted from the voter's balance at vote time (#967), so
/// transferring or flash-loaning tokens afterwards cannot rewrite it.
///
/// # Errors
/// * `CampaignNotFound` - No campaign with the given ID.
/// * `CampaignAlreadyVerified` - The campaign is already verified.
/// * `CampaignNotActive` - The campaign is cancelled or inactive.
/// * `DeadlinePassed` - The voting period has closed (deadline exceeded).
/// * `NotTokenHolder` - The voter holds no tokens or is below the minimum.
/// * `AlreadyVoted` - The voter has already cast a vote on this campaign.
pub fn cast_vote(env: &Env, campaign_id: u32, voter: Address, approve: bool) -> Result<(), Error> {
    voter.require_auth();

    let weight = record_vote(env, campaign_id, &voter, approve)?;

    // Data shape documented in EVENT_PAYLOADS.md as (approve: bool, weight: i128).
    // Report the weight actually added to the tally rather than a hard-coded 1.
    env.events().publish(
        ("campaign_vote_cast", campaign_id, voter),
        (approve, weight),
    );

    Ok(())
}

/// Directly verifies a campaign. May only be called by the admin.
///
/// # Errors
/// * `CampaignNotFound` - No campaign with the given ID.
/// * `CampaignNotActive` - The campaign is cancelled or inactive.
/// * `AdminVerificationConflict` - The campaign is already verified.
pub fn admin_verify(env: &Env, campaign_id: u32) -> Result<(), Error> {
    // Authorization is enforced by the `verify_campaign` / `verify_campaigns`
    // entrypoints before this helper is called. A second `require_auth` here
    // would duplicate the auth root in the same frame (#965 audit).
    let mut campaign = get_campaign_or_error(env, campaign_id)?;
    if campaign.is_cancelled() {
        return Err(Error::CampaignNotActive);
    }
    if campaign.is_verified() {
        return Err(Error::VerificationConflict);
    }
    require_active_campaign(&campaign)?;
    transition(CampaignState::of(&campaign), CampaignState::Verified)?;

    bump_campaign(env, campaign_id);
    bump_votes(env, campaign_id);
    campaign.set_verified(true);
    // set_campaign persists the verified campaign and refreshes its persistent
    // TTL through the shared persistent_set helper.
    set_campaign(env, campaign_id, &campaign);
    increment_verified_campaign_count(env);
    env.events().publish(("campaign_verified", campaign_id), ());

    Ok(())
}

/// Checks vote counts against quorum and threshold, then marks the campaign verified if passed.
///
/// # Errors
/// * `CampaignNotFound` - No campaign with the given ID.
/// * `CampaignNotActive` - The campaign is cancelled or inactive.
/// * `DeadlinePassed` - The voting period has closed (deadline exceeded).
/// * `CommunityVerificationConflict` - The campaign is already verified.
/// * `VotingQuorumNotMet` - Fewer votes than the required quorum.
/// * `VotingThresholdNotMet` - Approval percentage is below the required threshold.
pub fn verify_with_votes(env: &Env, campaign_id: u32) -> Result<(), Error> {
    let mut campaign = get_campaign_or_error(env, campaign_id)?;
    if campaign.is_cancelled() {
        return Err(Error::CampaignNotActive);
    }
    if campaign.is_verified() {
        return Err(Error::VerificationConflict);
    }
    require_active_campaign(&campaign)?;
    if env.ledger().timestamp() > campaign.deadline {
        return Err(Error::DeadlinePassed);
    }

    let approve_votes = get_approve_votes(env, campaign_id);
    let reject_votes = get_reject_votes(env, campaign_id);
    let total_votes = approve_votes
        .checked_add(reject_votes)
        .ok_or(Error::Overflow)?;

    let min_quorum = get_min_votes_quorum(env, DEFAULT_MIN_VOTES_QUORUM);
    if total_votes < min_quorum {
        return Err(Error::VotingQuorumNotMet);
    }

    // The approval decision is stake-weighted (#1054): the weight tallies
    // accumulated by `record_vote` decide the outcome, while `total_votes`
    // above still enforces a minimum number of distinct participants. The
    // per-vote weight was snapshotted at cast time (#967), so later transfers
    // or flash-loan repayment cannot change it.
    let approve_weight = get_approve_weight(env, campaign_id);
    let reject_weight = get_reject_weight(env, campaign_id);
    let total_weight = approve_weight
        .checked_add(reject_weight)
        .ok_or(Error::Overflow)?;
    let threshold = effective_approval_threshold_bps(env, campaign.category);
    let approval_bps = calculate_weighted_approval_bps(approve_weight, total_weight)?;
    if approval_bps < threshold as i128 {
        return Err(Error::VotingThresholdNotMet);
    }

    bump_campaign(env, campaign_id);
    bump_votes(env, campaign_id);
    transition(CampaignState::of(&campaign), CampaignState::Verified)?;

    campaign.set_verified(true);
    set_campaign(env, campaign_id, &campaign);
    increment_verified_campaign_count(env);
    env.events()
        .publish(("campaign_verified", campaign_id), approve_votes);

    Ok(())
}

/// Delegates the caller's voting rights to a designated community delegate.
///
/// # Errors
/// * `ContractPaused` - The contract is paused.
/// * `ValidationFailed` - Delegator cannot delegate to themselves.
/// * `NotTokenHolder` - Delegator holds no tokens or is below the minimum balance.
pub fn delegate_votes(env: &Env, delegator: Address, delegate: Address) -> Result<(), Error> {
    require_not_paused(env)?;
    delegator.require_auth();
    if delegator == delegate {
        return Err(Error::ValidationFailed);
    }
    let balance = crate::lifecycle::token_client(env).balance(&delegator);
    if balance <= 0 {
        return Err(Error::NotTokenHolder);
    }
    let min_voting_balance = get_min_voting_balance(env);
    if balance < min_voting_balance {
        return Err(Error::NotTokenHolder);
    }

    bump_instance_ttl(env);
    set_vote_delegate(env, &delegator, &delegate);

    env.events()
        .publish(("vote_delegated", delegator), delegate);

    Ok(())
}

/// Revokes an existing vote delegation.
///
/// # Errors
/// * `ContractPaused` - The contract is paused.
/// * `ValidationFailed` - No active delegation exists for this delegator.
pub fn undelegate_votes(env: &Env, delegator: Address) -> Result<(), Error> {
    require_not_paused(env)?;
    delegator.require_auth();
    if get_vote_delegate(env, &delegator).is_none() {
        return Err(Error::ValidationFailed);
    }

    bump_instance_ttl(env);
    remove_vote_delegate(env, &delegator);

    env.events().publish(("vote_undelegated", delegator), ());

    Ok(())
}

/// Returns the active delegate for a given delegator, if one has been assigned.
pub fn get_delegate(env: &Env, delegator: Address) -> Option<Address> {
    get_vote_delegate(env, &delegator)
}

/// Casts a vote on behalf of a delegator who delegated their voting rights to the caller.
///
/// # Errors
/// * `NotAuthorized` - Caller is not the registered delegate of the delegator.
/// * `CampaignNotFound` - No campaign with the given ID.
/// * `CampaignAlreadyVerified` - The campaign is already verified.
/// * `CampaignNotActive` - The campaign is cancelled or inactive.
/// * `DeadlinePassed` - The voting period has closed.
/// * `NotTokenHolder` - The delegator holds no tokens or is below the minimum.
/// * `AlreadyVoted` - The delegator has already cast a vote on this campaign.
pub fn cast_delegated_vote(
    env: &Env,
    campaign_id: u32,
    delegate: Address,
    delegator: Address,
    approve: bool,
) -> Result<(), Error> {
    delegate.require_auth();

    match get_vote_delegate(env, &delegator) {
        Some(d) if d == delegate => {}
        _ => return Err(Error::NotAuthorized),
    }

    // The delegator is the voter of record: eligibility, the one-vote rule and
    // the tally all apply to them, exactly as for a direct vote. The returned
    // weight is the one actually added to the tally.
    let weight = record_vote(env, campaign_id, &delegator, approve)?;

    env.events().publish(
        ("campaign_delegated_vote_cast", campaign_id, delegate),
        (delegator, approve, weight),
    );

    Ok(())
}
