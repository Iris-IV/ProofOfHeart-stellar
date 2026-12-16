//! # Emergency withdrawal — admin last-resort fund recovery (#802)
//!
//! **This is a last-resort function.** It exists only to recover contributions
//! that are otherwise permanently locked because a campaign was misconfigured
//! — the canonical case being a creator address that is a dead or locked
//! account, so `withdraw_funds` (which pays the creator) can never succeed and
//! the escrowed tokens have no exit path.
//!
//! It is deliberately slow and loud:
//!
//! * **Two steps.** `emergency_withdraw` only *proposes*; funds move only when
//!   a separate `execute_emergency_withdrawal` call is made afterwards.
//! * **Mandatory 7-day timelock.** `execute_emergency_withdrawal` reverts with
//!   `ValidationFailed` until `EMERGENCY_WITHDRAWAL_TIMELOCK_SECS` has
//!   elapsed since the proposal. The
//!   delay is not admin-configurable.
//! * **Prominent events.** `emergency_withdrawal_proposed`,
//!   `emergency_withdrawal_cancelled` and `emergency_withdrawal_executed` are
//!   emitted with the campaign id, the acting admin, the recipient and the
//!   amount so indexers and watchers can alarm on them.
//!
//! Scope: this recovers the escrowed contribution principal
//! (`effective_amount_raised`) of a campaign that **met its funding goal** but
//! can no longer pay it out. That is the only state in which contributions are
//! genuinely locked — a campaign that never reached its goal lets every
//! contributor self-serve a refund via `claim_refund` after the deadline, and
//! a cancelled campaign does the same immediately, so those are refused here
//! (`FundingGoalNotReached` / `CampaignNotActive`) and left to the existing
//! refund path. It also does **not** touch a campaign's revenue-sharing pool —
//! contributors keep claiming revenue via `claim_revenue` as normal.

use soroban_sdk::{Address, Env};

use crate::errors::Error;
use crate::lifecycle::{assert_admin, campaign_token_client, get_campaign_or_error};
use crate::storage::{
    bump_instance_ttl, decrement_active_campaign_count, get_campaign, get_campaign_count,
    get_campaign_reserve, get_campaign_token, get_contributor_count, get_emergency_withdrawal,
    get_revenue_pool, get_total_raised_global, remove_emergency_withdrawal, set_campaign,
    set_emergency_withdrawal, set_total_raised_global,
};
use crate::types::EmergencyWithdrawal;

/// Proposes an emergency withdrawal of a campaign's escrowed funds to
/// `recipient`, starting the mandatory timelock (#802).
///
/// Moves no funds. Emits `emergency_withdrawal_proposed`. The proposal must
/// then sit for `EMERGENCY_WITHDRAWAL_TIMELOCK_SECS` before
/// `execute_emergency_withdrawal` will run.
///
/// # Errors
/// * `NotAuthorized` — caller is not the stored admin.
/// * `CampaignNotFound` — no campaign with that id.
/// * `CampaignNotActive` — the campaign is already cancelled.
/// * `FundsAlreadyWithdrawn` — funds have already left the escrow.
/// * `FundingGoalNotReached` — the goal was never met, so contributors can
///   refund themselves; emergency recovery does not apply.
/// * `NoFundsToWithdraw` — the campaign holds no escrowed principal.
/// * `ValidationFailed` — a proposal is already pending (cancel it first),
///   or another precondition was violated.
pub(crate) fn emergency_withdraw(
    env: &Env,
    admin: Address,
    campaign_id: u32,
    recipient: Address,
) -> Result<(), Error> {
    assert_admin(env, &admin)?;

    let campaign = get_campaign_or_error(env, campaign_id)?;
    if campaign.is_cancelled() {
        return Err(Error::CampaignNotActive);
    }
    if campaign.funds_withdrawn() {
        return Err(Error::FundsAlreadyWithdrawn);
    }
    // Only funds that reached the goal are truly locked: a failed campaign is
    // refundable via `claim_refund`. Using `amount_raised` (the monotonic
    // audit total, never decremented by refunds) matches the goal-met check in
    // `cancel_campaign`.
    if campaign.amount_raised < campaign.funding_goal {
        return Err(Error::FundingGoalNotReached);
    }
    if campaign.effective_amount_raised <= 0 {
        return Err(Error::NoFundsToWithdraw);
    }

    if get_emergency_withdrawal(env, campaign_id).is_some() {
        return Err(Error::ValidationFailed);
    }

    // Calculate remaining escrow after milestone payouts (#1479).
    let milestones = crate::storage::get_campaign_milestones(env, campaign_id);
    let mut claimed_total: i128 = 0;
    for ms in milestones.iter() {
        if crate::storage::is_milestone_claimed(env, campaign_id, ms.id) {
            let payout = campaign
                .effective_amount_raised
                .checked_mul(ms.payout_bps as i128)
                .ok_or(Error::Overflow)?
                .checked_div(10_000)
                .ok_or(Error::Overflow)?;
            claimed_total = claimed_total.checked_add(payout).ok_or(Error::Overflow)?;
        }
    }
    let remaining_escrow = campaign
        .effective_amount_raised
        .checked_sub(claimed_total)
        .ok_or(Error::Overflow)?;

    if remaining_escrow <= 0 {
        return Err(Error::NoFundsToWithdraw);
    }

    let proposed_at = env.ledger().timestamp();
    let execute_after = proposed_at
        .checked_add(crate::EMERGENCY_WITHDRAWAL_TIMELOCK_SECS)
        .ok_or(Error::Overflow)?;

    bump_instance_ttl(env);
    set_emergency_withdrawal(
        env,
        campaign_id,
        &EmergencyWithdrawal {
            recipient: recipient.clone(),
            proposed_at,
            execute_after,
        },
    );

    env.events().publish(
        ("emergency_withdrawal_proposed", campaign_id, admin),
        (recipient, execute_after, remaining_escrow),
    );

    Ok(())
}

/// Cancels a pending emergency withdrawal before it is executed (#802).
///
/// Emits `emergency_withdrawal_cancelled`. Cancelling and re-proposing
/// restarts the timelock from zero.
///
/// # Errors
/// * `NotAuthorized` — caller is not the stored admin.
/// * `ValidationFailed` — nothing is pending for this campaign.
pub(crate) fn cancel_emergency_withdrawal(
    env: &Env,
    admin: Address,
    campaign_id: u32,
) -> Result<(), Error> {
    assert_admin(env, &admin)?;

    let pending = get_emergency_withdrawal(env, campaign_id).ok_or(Error::ValidationFailed)?;

    bump_instance_ttl(env);
    remove_emergency_withdrawal(env, campaign_id);

    env.events().publish(
        ("emergency_withdrawal_cancelled", campaign_id, admin),
        pending.recipient,
    );

    Ok(())
}

/// Executes a pending emergency withdrawal once its timelock has elapsed,
/// transferring the campaign's escrowed principal to the recipient recorded
/// at proposal time (#802).
///
/// Marks the campaign withdrawn and inactive, so no other payout path can
/// double-spend the recovered funds. Emits `emergency_withdrawal_executed`.
///
/// # Errors
/// * `NotAuthorized` — caller is not the stored admin.
/// * `ValidationFailed` — nothing is pending for this campaign.
/// * `ValidationFailed` — nothing is pending, or the 7-day timelock has not
///   elapsed.
/// * `CampaignNotFound` — the campaign disappeared (should not happen).
/// * `CampaignNotActive` / `FundsAlreadyWithdrawn` — the campaign reached a
///   terminal state after the proposal; the stale proposal is cleared.
/// * `NoFundsToWithdraw` — nothing left to recover; the stale proposal is
///   cleared.
pub(crate) fn execute_emergency_withdrawal(
    env: &Env,
    admin: Address,
    campaign_id: u32,
) -> Result<(), Error> {
    assert_admin(env, &admin)?;

    let pending = get_emergency_withdrawal(env, campaign_id).ok_or(Error::ValidationFailed)?;

    if env.ledger().timestamp() < pending.execute_after {
        return Err(Error::ValidationFailed);
    }

    let mut campaign = get_campaign_or_error(env, campaign_id)?;

    // The campaign could have been cancelled or withdrawn during the timelock
    // window (e.g. a rescued creator key withdrew normally). Clear the now
    // meaningless proposal rather than leaving it dangling.
    if campaign.is_cancelled() {
        remove_emergency_withdrawal(env, campaign_id);
        return Err(Error::CampaignNotActive);
    }
    if campaign.funds_withdrawn() {
        remove_emergency_withdrawal(env, campaign_id);
        return Err(Error::FundsAlreadyWithdrawn);
    }

    // Calculate how much has already been claimed via milestones (#1479).
    // The emergency withdrawal can only transfer funds that remain in escrow.
    let milestones = crate::storage::get_campaign_milestones(env, campaign_id);
    let mut claimed_total: i128 = 0;
    for ms in milestones.iter() {
        if crate::storage::is_milestone_claimed(env, campaign_id, ms.id) {
            // claimed = effective_amount_raised * payout_bps / 10_000
            let payout = campaign
                .effective_amount_raised
                .checked_mul(ms.payout_bps as i128)
                .ok_or(Error::Overflow)?
                .checked_div(10_000)
                .ok_or(Error::Overflow)?;
            claimed_total = claimed_total.checked_add(payout).ok_or(Error::Overflow)?;
        }
    }

    // Remaining escrow = effective_amount_raised - claimed_total
    let amount = campaign
        .effective_amount_raised
        .checked_sub(claimed_total)
        .ok_or(Error::Overflow)?;

    if amount <= 0 {
        remove_emergency_withdrawal(env, campaign_id);
        return Err(Error::NoFundsToWithdraw);
    }

    bump_instance_ttl(env);

    // State first (CEI): a malicious token contract must not be able to
    // re-enter and drain the escrow twice. After this, the campaign is
    // withdrawn+inactive and holds no escrowed principal.
    campaign.set_funds_withdrawn(true);
    campaign.set_active(false);
    campaign.effective_amount_raised = 0;
    set_campaign(env, campaign_id, &campaign);
    decrement_active_campaign_count(env);
    remove_emergency_withdrawal(env, campaign_id);

    let total_raised = get_total_raised_global(env);
    set_total_raised_global(
        env,
        total_raised.checked_sub(amount).ok_or(Error::Overflow)?,
    );

    // Interaction last.
    let client = campaign_token_client(env, campaign_id);
    client.transfer(&env.current_contract_address(), &pending.recipient, &amount);

    env.events().publish(
        ("emergency_withdrawal_executed", campaign_id, admin),
        (pending.recipient, amount),
    );

    Ok(())
}

/// Rescues stranded foreign tokens accidentally sent to the contract (#1037).
///
/// Only non-escrow tokens may be rescued: `token` must differ from the
/// platform token, must not be on the campaign-currency allowlist, and the
/// requested amount must fit within the contract balance after reserving all
/// campaign contribution, reserve, and revenue obligations in that token.
/// This protects campaigns that remain pinned to a token after it is
/// disallowed. Reuses `ValidationFailed` (error enum is at the 50-case XDR cap,
/// so no new variant is introduced).
pub(crate) fn rescue_stranded_tokens(
    env: &Env,
    admin: Address,
    token: Address,
    to: Address,
    amount: i128,
) -> Result<(), Error> {
    assert_admin(env, &admin)?;
    if amount <= 0 {
        return Err(Error::ValidationFailed);
    }
    if token == crate::storage::get_token(env) {
        return Err(Error::ValidationFailed);
    }
    if crate::storage::is_token_allowed(env, &token) {
        return Err(Error::ValidationFailed);
    }

    // The allowlist only controls new campaign creation; campaigns keep their
    // pinned token after it is removed. Reserve all funds attributable to
    // campaigns in this token before considering any balance recoverable.
    // Cancelled campaigns use the original raised total as a conservative
    // bound while refunds remain outstanding. Pending creator reserves and
    // revenue pools are also obligations, even after contribution withdrawal.
    let contract_address = env.current_contract_address();
    let contract_balance = soroban_sdk::token::Client::new(env, &token).balance(&contract_address);
    let maximum_escrow = contract_balance
        .checked_sub(amount)
        .ok_or(Error::ValidationFailed)?;
    let mut escrowed = 0i128;
    for campaign_id in 1..=get_campaign_count(env) {
        let campaign = get_campaign(env, campaign_id).ok_or(Error::ValidationFailed)?;
        if get_campaign_token(env, campaign_id) != token {
            continue;
        }

        let contribution_escrow =
            if campaign.is_cancelled() && get_contributor_count(env, campaign_id) > 0 {
                campaign.amount_raised
            } else if campaign.funds_withdrawn() {
                0
            } else {
                campaign.effective_amount_raised
            };
        let reserve = get_campaign_reserve(env, campaign_id)
            .filter(|reserve| !reserve.released)
            .map(|reserve| reserve.amount)
            .unwrap_or(0);
        let revenue_pool = get_revenue_pool(env, campaign_id);
        escrowed = escrowed
            .checked_add(contribution_escrow)
            .and_then(|total| total.checked_add(reserve))
            .and_then(|total| total.checked_add(revenue_pool))
            .ok_or(Error::Overflow)?;
        if escrowed > maximum_escrow {
            return Err(Error::ValidationFailed);
        }
    }

    bump_instance_ttl(env);
    soroban_sdk::token::Client::new(env, &token).transfer(&contract_address, &to, &amount);
    env.events()
        .publish(("stranded_tokens_rescued", token, to), amount);
    Ok(())
}
