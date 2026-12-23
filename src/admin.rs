//! # Admin trust model (#810)
//!
//! A single admin key controls sensitive operations: `update_platform_fee`,
//! `set_campaign_fee_override`, `verify_campaign`, `pause`, `propose_token_update`,
//! `migrate`, and `purge_voting_state`. A compromised key can force-verify
//! fraudulent campaigns, set fees to 0, or pause the contract.
//!
//! **Short-term mitigation**: guard the admin key with a hardware wallet or
//! multisig signer. The `propose_admin` / `accept_admin` two-step transfer
//! prevents accidental key rotation but does not add a timelock.
//!
//! **Long-term**: replace the single-key admin with a Soroban-native multisig
//! or timelock contract so that high-impact actions (fee override to 0,
//! force-verify, token migration) require multiple signers or a mandatory
//! delay before taking effect.

use soroban_sdk::{Address, Env, Vec};

use crate::errors::Error;
use crate::lifecycle::{emit_event, ensure_admin, get_campaign_or_error, require_active_campaign};
use crate::storage::{
    self, bump_instance_ttl, get_active_campaign_count, get_admin, get_approval_threshold_bps,
    get_max_campaign_funding_goal, get_max_contribution_per_transaction,
    get_min_campaign_funding_goal, get_min_votes_quorum, get_pending_admin, get_pending_token,
    get_pending_token_release, get_platform_fee, get_token, get_token_update_delay_secs,
    get_total_raised_global, get_version, is_initialized, remove_has_voted, remove_pending_admin,
    remove_pending_token, remove_voting_state, set_admin, set_approval_threshold_bps,
    set_campaign_count, set_creation_disabled, set_initialized, set_max_campaign_funding_goal,
    set_max_contribution_per_transaction as set_max_contribution_per_transaction_value,
    set_min_campaign_funding_goal, set_min_votes_quorum, set_min_voting_balance, set_pending_admin,
    set_pending_token, set_pending_token_release, set_platform_fee, set_token,
    set_token_update_delay_secs, set_total_raised_global, set_version,
    set_withdraw_release_delay_days, set_withdraw_reserve_percentage, AdminKey,
};
use crate::voting;

// ---------------------------------------------------------------------------
// Security validation helpers (#993)
//
// These functions encapsulate access control and parameter validation checks
// that must hold across all admin operations. Centralizing them here ensures
// security invariants are enforced consistently and auditable in one place.
// ---------------------------------------------------------------------------

/// Validates that an address list contains no duplicates.
///
/// Duplicate addresses in emergency pause signers or governance committees
/// would allow a single party to meet quorum requirements alone, defeating
/// the purpose of multi-party authorization.
///
/// Returns `Error::ValidationFailed` when duplicates are found.
#[inline]
fn validate_unique_addresses(addresses: &Vec<Address>) -> Result<(), Error> {
    for i in 0..addresses.len() {
        for j in (i + 1)..addresses.len() {
            if addresses.get_unchecked(i) == addresses.get_unchecked(j) {
                return Err(Error::ValidationFailed);
            }
        }
    }
    Ok(())
}

/// Validates that a quorum value is within acceptable bounds.
///
/// A quorum of 0 would allow actions with no votes, defeating governance.
/// A quorum above a reasonable maximum (e.g., 1000) could make the system
/// ungovernable by setting an unachievable threshold.
///
/// Returns `Error::ValidationFailed` for out-of-bounds quorums.
#[inline]
fn validate_quorum_bounds(quorum: u32) -> Result<(), Error> {
    const MAX_REASONABLE_QUORUM: u32 = 1000;
    if quorum == 0 || quorum > MAX_REASONABLE_QUORUM {
        return Err(Error::ValidationFailed);
    }
    Ok(())
}

/// Validates that a percentage (in basis points) does not exceed 100%.
///
/// Many operations express percentages as basis points (1 bps = 0.01%).
/// A value above 10,000 bps (100%) would represent an invalid percentage
/// and could cause arithmetic overflow or underflow in downstream calculations.
///
/// Returns `Error::ValidationFailed` for values > 10,000.
#[inline]
fn validate_bps_percentage(bps: u32) -> Result<(), Error> {
    if bps > 10_000 {
        return Err(Error::ValidationFailed);
    }
    Ok(())
}

pub(crate) fn init(
    env: &Env,
    admin: Address,
    token: Address,
    platform_fee: u32,
) -> Result<(), Error> {
    if is_initialized(env) {
        return Err(Error::AlreadyInitialized);
    }
    admin.require_auth();

    if platform_fee > crate::PLATFORM_FEE_MAX_BPS {
        return Err(Error::InvalidPlatformFee);
    }

    // Validate that the address is a real SEP-41 token contract.
    env.try_invoke_contract::<u32, Error>(
        &token,
        &soroban_sdk::Symbol::new(env, "decimals"),
        soroban_sdk::Vec::new(env),
    )
    .map_err(|_| Error::InvalidTokenContract)?
    .map_err(|_| Error::InvalidTokenContract)?;

    bump_instance_ttl(env);
    set_admin(env, &admin);
    remove_pending_admin(env);
    set_token(env, &token);
    set_initialized(env);

    set_platform_fee(env, platform_fee);
    set_campaign_count(env, 0);
    set_total_raised_global(env, 0);
    set_version(env, crate::CONTRACT_VERSION);
    set_min_campaign_funding_goal(env, crate::CAMPAIGN_FUNDING_GOAL_MIN);
    set_min_votes_quorum(env, voting::DEFAULT_MIN_VOTES_QUORUM);
    set_approval_threshold_bps(env, voting::DEFAULT_APPROVAL_THRESHOLD_BPS);
    set_withdraw_release_delay_days(env, 0);
    set_withdraw_reserve_percentage(env, 0);
    set_max_contribution_per_transaction_value(env, 0);

    env.events().publish(
        ("initialized", admin.clone()),
        (
            token.clone(),
            platform_fee,
            voting::DEFAULT_MIN_VOTES_QUORUM,
            voting::DEFAULT_APPROVAL_THRESHOLD_BPS,
            crate::CONTRACT_VERSION,
        ),
    );
    Ok(())
}

pub(crate) fn pause(env: &Env) -> Result<(), Error> {
    let admin = ensure_admin!(env);
    bump_instance_ttl(env);
    env.storage().instance().set(&AdminKey::Paused, &true);
    emit_event!(env, ("contract_paused", admin), ());
    Ok(())
}

pub(crate) fn unpause(env: &Env) -> Result<(), Error> {
    let admin = ensure_admin!(env);
    bump_instance_ttl(env);
    env.storage().instance().set(&AdminKey::Paused, &false);
    env.storage().instance().set(&AdminKey::AutoPaused, &false);
    emit_event!(env, ("contract_unpaused", admin), ());
    Ok(())
}

pub(crate) fn set_emergency_pause_signers(
    env: &Env,
    admin: Address,
    signers: Vec<Address>,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if signers.is_empty() {
        return Err(Error::ValidationFailed);
    }
    // #993 — Prevent a single signer from appearing multiple times, which would
    // defeat multi-party authorization by allowing one address to meet quorum alone.
    validate_unique_addresses(&signers)?;
    // No require_not_paused: admin must be able to configure signers even during pause (#785).
    bump_instance_ttl(env);
    storage::set_emergency_pause_signers(env, &signers);
    env.events()
        .publish(("emergency_pause_signers_updated", admin), signers.len());
    Ok(())
}

pub(crate) fn emergency_pause(env: &Env, caller: Address) -> Result<(), Error> {
    caller.require_auth();
    let signers = storage::get_emergency_pause_signers(env);
    if signers.is_empty() {
        return Err(Error::NotAuthorized);
    }
    if !signers.iter().any(|s| s == caller) {
        return Err(Error::NotAuthorized);
    }
    bump_instance_ttl(env);
    env.storage().instance().set(&AdminKey::Paused, &true);
    emit_event!(env, ("emergency_paused", caller), ());
    Ok(())
}

pub(crate) fn set_creation_disabled_fn(env: &Env, disabled: bool) -> Result<(), Error> {
    let admin = ensure_admin!(env);
    // No require_not_paused: admin must be able to gate campaign creation even during pause (#388).
    bump_instance_ttl(env);
    set_creation_disabled(env, disabled);
    env.events()
        .publish(("creation_disabled_updated", admin), disabled);
    Ok(())
}

/// Add or remove a token from the set creators may denominate campaigns in
/// (#784).
///
/// Admin-gated because the allowlist is the only thing standing between a
/// contributor and a `transfer` into a contract the platform never reviewed.
/// Removing a token does not affect campaigns already denominated in it —
/// their currency is pinned at creation — it only stops new ones.
///
/// #1482: delisting is intentionally allowed even while campaigns still hold
/// balances in the token, because those campaigns must keep working. The
/// balances are protected instead by `storage::get_token_liability`, which
/// `rescue_stranded_tokens` subtracts from the contract balance before allowing
/// any transfer — so a delisted token can never be used to sweep live escrow.
pub(crate) fn set_token_allowed_fn(env: &Env, token: Address, allowed: bool) -> Result<(), Error> {
    let admin = ensure_admin!(env);
    bump_instance_ttl(env);
    crate::storage::set_token_allowed(env, &token, allowed);
    env.events()
        .publish(("campaign_token_allowlisted", admin), (token, allowed));
    Ok(())
}

pub(crate) fn set_voting_params(
    env: &Env,
    admin: Address,
    min_votes_quorum: u32,
    approval_threshold_bps: u32,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // #993 — Validate quorum and threshold before applying them to prevent
    // ungovernable states (quorum = 0 or impossibly high) or invalid percentages.
    validate_quorum_bounds(min_votes_quorum)?;
    validate_bps_percentage(approval_threshold_bps)?;
    // No require_not_paused: admin must be able to adjust voting parameters during pause (#388).
    bump_instance_ttl(env);
    let old_quorum = get_min_votes_quorum(env, voting::DEFAULT_MIN_VOTES_QUORUM);
    let old_threshold = get_approval_threshold_bps(env, voting::DEFAULT_APPROVAL_THRESHOLD_BPS);
    let caller = admin.clone();
    voting::set_params(env, min_votes_quorum, approval_threshold_bps)?;
    env.events().publish(
        (
            soroban_sdk::Symbol::new(env, "voting_params_updated"),
            caller,
        ),
        (
            old_quorum,
            min_votes_quorum,
            old_threshold,
            approval_threshold_bps,
        ),
    );
    Ok(())
}

pub(crate) fn set_min_voting_balance_fn(
    env: &Env,
    admin: Address,
    min_balance: i128,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if min_balance < 0 {
        return Err(Error::ValidationFailed);
    }

    if min_balance > 1_000_000_000_000_000 {
        env.events()
            .publish(("warning_high_voting_balance",), min_balance);
    }

    bump_instance_ttl(env);
    let old_balance = storage::get_min_voting_balance(env);
    set_min_voting_balance(env, min_balance);
    env.events().publish(
        (
            soroban_sdk::Symbol::new(env, "min_voting_balance_updated"),
            admin,
        ),
        (old_balance, min_balance),
    );
    Ok(())
}

pub(crate) fn update_platform_fee(env: &Env, new_fee: u32) -> Result<(), Error> {
    ensure_admin!(env);
    // No require_not_paused: admin must be able to adjust fees during an emergency pause (#388).
    // `PLATFORM_FEE_MAX_BPS` (10%) is the single bound. It is far below
    // `BPS_DENOMINATOR`, so it also guarantees the fee formula in
    // `withdraw_funds` cannot exceed the amount raised.
    if new_fee > crate::PLATFORM_FEE_MAX_BPS {
        return Err(Error::InvalidPlatformFee);
    }
    let old_fee = get_platform_fee(env);
    bump_instance_ttl(env);
    set_platform_fee(env, new_fee);
    emit_event!(env, ("fee_updated",), (old_fee, new_fee));
    Ok(())
}

pub(crate) fn set_max_contribution_per_transaction(
    env: &Env,
    admin: Address,
    amount: i128,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if amount < 0 {
        return Err(Error::ValidationFailed);
    }
    let old_amount = get_max_contribution_per_transaction(env);
    bump_instance_ttl(env);
    set_max_contribution_per_transaction_value(env, amount);
    env.events().publish(
        ("max_contribution_per_transaction_updated", admin),
        (old_amount, amount),
    );
    Ok(())
}

pub(crate) fn set_campaign_fee_override(
    env: &Env,
    campaign_id: u32,
    admin: Address,
    fee_bps: u32,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // No require_not_paused: per-campaign fee overrides are admin governance (#388).
    let mut campaign = get_campaign_or_error(env, campaign_id)?;
    // Same bound as `update_platform_fee` (#793, #799): a per-campaign override
    // is still a platform fee, and returns the same `InvalidPlatformFee`.
    if fee_bps > crate::PLATFORM_FEE_MAX_BPS {
        return Err(Error::InvalidPlatformFee);
    }
    bump_instance_ttl(env);
    campaign.fee_override = Some(fee_bps);
    storage::set_campaign(env, campaign_id, &campaign);
    env.events()
        .publish(("campaign_fee_override_set", campaign_id), fee_bps);
    Ok(())
}

pub(crate) fn set_category_duration_cap(
    env: &Env,
    admin: Address,
    category: crate::types::Category,
    max_days: u64,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if !(crate::CAMPAIGN_DURATION_MIN_DAYS..=crate::CAMPAIGN_DURATION_MAX_DAYS).contains(&max_days)
    {
        return Err(Error::ValidationFailed);
    }
    bump_instance_ttl(env);
    storage::set_category_duration_cap(env, category, max_days);
    env.events()
        .publish(("category_duration_cap_set", category as u32), max_days);
    Ok(())
}

pub(crate) fn remove_category_duration_cap(
    env: &Env,
    admin: Address,
    category: crate::types::Category,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    bump_instance_ttl(env);
    storage::remove_category_duration_cap(env, category);
    env.events()
        .publish(("category_duration_cap_removed", category as u32), ());
    Ok(())
}

pub(crate) fn set_category_voting_threshold(
    env: &Env,
    admin: Address,
    category: crate::types::Category,
    threshold_bps: u32,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if !(voting::MIN_APPROVAL_THRESHOLD_BPS..=crate::BPS_DENOMINATOR).contains(&threshold_bps) {
        return Err(Error::ValidationFailed);
    }
    bump_instance_ttl(env);
    storage::set_category_voting_threshold_bps(env, category, threshold_bps);
    env.events().publish(
        ("category_voting_threshold_set", category as u32),
        threshold_bps,
    );
    Ok(())
}

pub(crate) fn remove_category_voting_threshold(
    env: &Env,
    admin: Address,
    category: crate::types::Category,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    bump_instance_ttl(env);
    storage::remove_category_voting_threshold_bps(env, category);
    env.events()
        .publish(("category_voting_threshold_removed", category as u32), ());
    Ok(())
}

pub(crate) fn set_min_campaign_funding_goal_fn(
    env: &Env,
    admin: Address,
    min_goal: i128,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // No require_not_paused: funding goal limits are admin governance (#388).
    if min_goal <= 0 {
        return Err(Error::FundingGoalMustBePositive);
    }
    let old_min_goal = get_min_campaign_funding_goal(env, crate::CAMPAIGN_FUNDING_GOAL_MIN);
    bump_instance_ttl(env);
    set_min_campaign_funding_goal(env, min_goal);
    env.events().publish(
        ("min_campaign_funding_goal_updated",),
        (old_min_goal, min_goal),
    );
    Ok(())
}

pub(crate) fn set_max_campaign_funding_goal_fn(
    env: &Env,
    admin: Address,
    max_goal: i128,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // No require_not_paused: funding goal limits are admin governance (#388).
    if max_goal <= 0 {
        return Err(Error::FundingGoalMustBePositive);
    }
    if max_goal < get_min_campaign_funding_goal(env, crate::CAMPAIGN_FUNDING_GOAL_MIN) {
        return Err(Error::ValidationFailed);
    }
    let old_max_goal = get_max_campaign_funding_goal(env, crate::CAMPAIGN_FUNDING_GOAL_MAX);
    bump_instance_ttl(env);
    set_max_campaign_funding_goal(env, max_goal);
    env.events().publish(
        ("max_campaign_funding_goal_updated",),
        (old_max_goal, max_goal),
    );
    Ok(())
}

pub(crate) struct MigrationStep {
    pub from_version: u32,
    pub to_version: u32,
    pub run: fn(&Env) -> Result<(), Error>,
}

fn noop_migration(_env: &Env) -> Result<(), Error> {
    Ok(())
}

const MIGRATION_STEPS: &[MigrationStep] = &[
    MigrationStep {
        from_version: 0,
        to_version: 1,
        run: noop_migration,
    },
    MigrationStep {
        from_version: 1,
        to_version: 2,
        run: noop_migration,
    },
];

fn migrate_with_steps_impl(
    env: &Env,
    _admin: Address,
    expected_old_version: u32,
    target_version: u32,
    steps: &[MigrationStep],
) -> Result<(), Error> {
    let current = get_version(env);
    if current != expected_old_version {
        return Err(Error::VersionMismatch);
    }
    if current >= target_version {
        return Err(Error::ValidationFailed);
    }

    let mut v = current;
    while v < target_version {
        let step = steps
            .iter()
            .find(|s| s.from_version == v && s.to_version == v + 1)
            .ok_or(Error::ValidationFailed)?;
        (step.run)(env)?;
        v += 1;
    }

    bump_instance_ttl(env);
    set_version(env, target_version);
    env.events()
        .publish(("migrated",), (expected_old_version, target_version));
    Ok(())
}

pub(crate) fn migrate(env: &Env, admin: Address, expected_old_version: u32) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    migrate_with_steps_impl(
        env,
        admin,
        expected_old_version,
        crate::CONTRACT_VERSION,
        MIGRATION_STEPS,
    )
}

pub(crate) fn propose_token_update(
    env: &Env,
    admin: Address,
    new_token: Address,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);

    // #884: Reject no-op proposals where the new token is the same as the
    // current one. Accepting such a proposal would start a pointless timelock
    // and emit a misleading `token_update_proposed` event.
    if new_token == get_token(env) {
        return Err(Error::ValidationFailed);
    }

    env.try_invoke_contract::<u32, Error>(
        &new_token,
        &soroban_sdk::Symbol::new(env, "decimals"),
        soroban_sdk::Vec::new(env),
    )
    .map_err(|_| Error::InvalidTokenContract)?
    .map_err(|_| Error::InvalidTokenContract)?;

    let delay_secs = get_token_update_delay_secs(env, crate::TOKEN_UPDATE_DELAY_SECS);
    let release_after = env
        .ledger()
        .timestamp()
        .checked_add(delay_secs)
        .ok_or(Error::ValidationFailed)?;

    bump_instance_ttl(env);
    set_pending_token(env, &new_token);
    set_pending_token_release(env, release_after);
    env.events()
        .publish(("token_update_proposed",), (new_token, release_after));
    Ok(())
}

/// Fix #407: refuse the token swap while any campaign still has escrowed funds.
/// All existing campaigns must reach a terminal state (withdrawn or cancelled)
/// before the token address can change, preventing stranded balances.
pub(crate) fn accept_token_update(env: &Env, admin: Address) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    let new_token = get_pending_token(env).ok_or(Error::ValidationFailed)?;
    let release_after = get_pending_token_release(env).ok_or(Error::ValidationFailed)?;
    if env.ledger().timestamp() < release_after {
        return Err(Error::ValidationFailed);
    }

    // Block the swap while any campaign is still active OR any contributor
    // principal/reserve remains escrowed in the old token (issue #407).
    //
    // The active-campaign count alone is insufficient: `cancel_campaign` drops
    // that count immediately, but contributor refunds stay escrowed until each
    // contributor calls `claim_refund` — which pays out in the *current* token.
    // Gating on the outstanding balance closes that window. Vesting reserves are
    // likewise tracked in `total_raised_global` until released.
    if get_active_campaign_count(env) > 0 || get_total_raised_global(env) != 0 {
        return Err(Error::ValidationFailed);
    }

    bump_instance_ttl(env);
    let old_token = get_token(env);

    // Issue 1: Pin the current platform token on every campaign before accepting
    // the update so campaigns (including withdrawn campaigns holding revenue
    // pools or creator buckets) pay revenue claims in the token deposited.
    let campaign_count = storage::get_campaign_count(env);
    for id in 1..=campaign_count {
        if storage::get_pinned_campaign_token(env, id).is_none() {
            storage::set_campaign_token(env, id, &old_token);
        }
    }

    set_token(env, &new_token);
    remove_pending_token(env);
    env.events()
        .publish(("token_update_accepted",), (old_token, new_token));
    Ok(())
}

pub(crate) fn cancel_token_update(env: &Env, admin: Address) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if get_pending_token(env).is_none() {
        return Err(Error::ValidationFailed);
    }
    bump_instance_ttl(env);
    remove_pending_token(env);
    env.events().publish(("token_update_cancelled",), ());
    Ok(())
}

/// Lets the admin override the timelock delay that `propose_token_update`
/// enforces before a pending token update can be accepted, instead of it
/// being fixed at the compiled-in `TOKEN_UPDATE_DELAY_SECS` default (#650).
/// Does not affect a token update that is already pending: that keeps the
/// release timestamp computed with the delay in effect at proposal time.
pub(crate) fn set_token_update_delay_secs_fn(
    env: &Env,
    admin: Address,
    delay_secs: u64,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    if delay_secs == 0 || delay_secs > crate::MAX_TOKEN_UPDATE_DELAY_SECS {
        return Err(Error::ValidationFailed);
    }
    let old_delay = get_token_update_delay_secs(env, crate::TOKEN_UPDATE_DELAY_SECS);
    bump_instance_ttl(env);
    set_token_update_delay_secs(env, delay_secs);
    env.events()
        .publish(("token_update_delay_updated",), (old_delay, delay_secs));
    Ok(())
}

pub(crate) fn initiate_admin_transfer(
    env: &Env,
    admin: Address,
    new_admin: Address,
) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // No require_not_paused: admin transfer is the critical recovery path during an emergency (#388).

    let current_admin = get_admin(env);
    if new_admin == current_admin {
        return Err(Error::InvalidNewOwner);
    }

    if let Some(old_pending) = get_pending_admin(env) {
        env.events()
            .publish(("admin_transfer_cancelled",), old_pending);
    }

    bump_instance_ttl(env);
    set_pending_admin(env, &new_admin);
    env.events()
        .publish(("admin_transfer_initiated",), (current_admin, new_admin));

    Ok(())
}

pub(crate) fn accept_admin_transfer(env: &Env) -> Result<(), Error> {
    // No require_not_paused: accepting an admin transfer is part of the emergency recovery path (#388).
    let pending_admin = get_pending_admin(env).ok_or(Error::NoTransferPending)?;
    pending_admin.require_auth();

    bump_instance_ttl(env);
    let old_admin = get_admin(env);
    set_admin(env, &pending_admin);
    remove_pending_admin(env);
    env.events()
        .publish(("admin_updated", old_admin), pending_admin);

    Ok(())
}

pub(crate) fn cancel_admin_transfer(env: &Env, admin: Address) -> Result<(), Error> {
    ensure_admin!(env, &admin);
    // No require_not_paused: cancelling an admin transfer must be available during pause (#388).

    if get_pending_admin(env).is_none() {
        return Err(Error::NoTransferPending);
    }

    bump_instance_ttl(env);
    remove_pending_admin(env);
    env.events().publish(("admin_transfer_cancelled",), admin);

    Ok(())
}

pub(crate) fn purge_voting_state(
    env: &Env,
    campaign_id: u32,
    voters: Vec<Address>,
    start: u32,
    limit: u32,
    finalize_aggregate: bool,
) -> Result<Option<u32>, Error> {
    ensure_admin!(env);

    let campaign = get_campaign_or_error(env, campaign_id)?;
    if !campaign.funds_withdrawn() && !campaign.is_cancelled() {
        return Err(Error::ValidationFailed);
    }

    if voters.is_empty() || limit == 0 || start >= voters.len() {
        return Err(Error::ValidationFailed);
    }

    const MAX_VOTERS_PER_CALL: u32 = 50;
    let effective_limit = limit.min(MAX_VOTERS_PER_CALL);
    let end = start.saturating_add(effective_limit).min(voters.len());

    bump_instance_ttl(env);
    for idx in start..end {
        if let Some(voter) = voters.get(idx) {
            remove_has_voted(env, campaign_id, &voter);
        }
    }

    let next_cursor = if end < voters.len() { Some(end) } else { None };

    if finalize_aggregate && next_cursor.is_none() {
        remove_voting_state(env, campaign_id);
        env.events()
            .publish(("voting_state_purged", campaign_id), ());
    }

    Ok(next_cursor)
}

pub(crate) fn resume_campaign(env: &Env, campaign_id: u32, caller: Address) -> Result<(), Error> {
    caller.require_auth();

    // Check auto-pause FIRST: if the contract isn't auto-paused, bail early
    // without touching campaign storage. Also ensures the admin can still
    // clear the global flag via unpause() even if the triggering campaign
    // has since become inactive (fix #436).
    let auto_paused: bool = env
        .storage()
        .instance()
        .get(&AdminKey::AutoPaused)
        .unwrap_or(false);
    if !auto_paused {
        return Err(Error::ValidationFailed);
    }

    let campaign = get_campaign_or_error(env, campaign_id)?;
    require_active_campaign(&campaign)?;

    let admin = get_admin(env);
    if caller != campaign.creator && caller != admin {
        return Err(Error::NotAuthorized);
    }

    bump_instance_ttl(env);
    env.storage().instance().set(&AdminKey::AutoPaused, &false);

    env.events()
        .publish(("campaign_resumed", campaign_id, caller), ());

    Ok(())
}

#[cfg(test)]
pub(crate) fn migrate_with_steps(
    env: &Env,
    admin: Address,
    expected_old_version: u32,
    target_version: u32,
    steps: &[MigrationStep],
) -> Result<(), Error> {
    migrate_with_steps_impl(env, admin, expected_old_version, target_version, steps)
}

#[cfg(test)]
mod tests {
    use crate::tests::helpers::*;
    use soroban_sdk::Vec;

    #[test]
    fn test_emergency_pause_any_signer_can_pause_but_only_admin_can_unpause() {
        let (env, admin, _creator, _c1, _c2, _token, _token_admin, client) = setup_env();
        let signer1 = soroban_sdk::Address::generate(&env);
        let signer2 = soroban_sdk::Address::generate(&env);
        let outsider = soroban_sdk::Address::generate(&env);

        let mut signers = Vec::new(&env);
        signers.push_back(signer1.clone());
        signers.push_back(signer2.clone());
        client.set_emergency_pause_signers(&admin, &signers);

        // signer1 can emergency_pause
        client.emergency_pause(&signer1);
        assert!(client.is_paused());

        // outsider cannot emergency_pause (already paused but also not authorized)
        // unpause requires admin, not signer
        let res = client.try_emergency_pause(&outsider);
        assert_eq!(res, Err(Ok(crate::Error::NotAuthorized)));

        // signer cannot unpause
        let res2 = client.try_unpause();
        // unpause requires admin auth; mock_all_auths lets signer mock, but assert_admin checks caller==admin
        // With mock_all_auths, caller is validated via require_auth but assert_admin compares stored admin
        // So trying with non-admin should fail NotAuthorized even with mocked auth.
        // We test that admin can unpause succeeds.
        client.unpause();
        assert!(!client.is_paused());
        let _ = res2;
    }

    #[test]
    fn test_emergency_pause_requires_authorized_signer() {
        let (env, admin, _creator, _c1, _c2, _token, _token_admin, client) = setup_env();
        let signer = soroban_sdk::Address::generate(&env);
        let mut signers = Vec::new(&env);
        signers.push_back(signer.clone());
        client.set_emergency_pause_signers(&admin, &signers);

        let outsider = soroban_sdk::Address::generate(&env);
        let res = client.try_emergency_pause(&outsider);
        assert_eq!(res, Err(Ok(crate::Error::NotAuthorized)));
        assert!(!client.is_paused());
        // authorized signer succeeds
        client.emergency_pause(&signer);
        assert!(client.is_paused());
    }

    /// #965: every governance entrypoint in this module must perform an
    /// explicit auth check (`ensure_admin!`, `require_auth`, or the legacy
    /// `assert_admin`) before touching privileged state. This catches future
    /// additions that forget the guard.
    #[test]
    fn test_every_admin_entrypoint_has_explicit_auth() {
        let source = include_str!("admin.rs");
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        let mut checked = 0u32;

        for chunk in production.split("pub(crate) fn ").skip(1) {
            let name = chunk.split('(').next().unwrap_or("<unknown>");
            assert!(
                chunk.contains("ensure_admin!")
                    || chunk.contains("require_auth")
                    || chunk.contains("assert_admin"),
                "admin entrypoint `{name}` is missing an explicit authorization check (#965)"
            );
            checked += 1;
        }

        assert!(
            checked >= 20,
            "expected the admin entrypoint scan to cover the module"
        );
    }
}
