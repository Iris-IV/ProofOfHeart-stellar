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
    bump_instance_ttl, decrement_active_campaign_count, get_campaign_token,
    get_emergency_withdrawal, get_total_raised_global, remove_emergency_withdrawal, set_campaign,
    set_emergency_withdrawal, set_total_raised_global, sub_token_liability,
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

/// Escrow still held for a campaign: the effective amount raised, less what
/// milestone claims have already paid out (#1479).
fn remaining_escrow(
    env: &Env,
    campaign: &crate::types::Campaign,
    campaign_id: u32,
) -> Result<i128, Error> {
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
    campaign
        .effective_amount_raised
        .checked_sub(claimed_total)
        .ok_or(Error::Overflow)
}

/// Removes an emergency-withdrawal proposal that can no longer be executed (#1491).
///
/// Only a proposal whose campaign is cancelled, already withdrawn, or has nothing
/// left in escrow is cleared. Anything else is refused and kept. Returns `Ok`, so
/// the removal persists. The cleanup lives in its own entrypoint because a call that
/// returns `Err` has all its writes reverted.
pub(crate) fn clear_stale_emergency_withdrawal(
    env: &Env,
    admin: Address,
    campaign_id: u32,
) -> Result<(), Error> {
    assert_admin(env, &admin)?;
    if get_emergency_withdrawal(env, campaign_id).is_none() {
        return Err(Error::ValidationFailed);
    }
    let campaign = get_campaign_or_error(env, campaign_id)?;
    let stale = campaign.is_cancelled()
        || campaign.funds_withdrawn()
        || remaining_escrow(env, &campaign, campaign_id)? <= 0;
    if !stale {
        return Err(Error::ValidationFailed);
    }
    remove_emergency_withdrawal(env, campaign_id);
    env.events()
        .publish(("emergency_withdrawal_cleared", campaign_id), ());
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
///   terminal state after the proposal. Use `clear_stale_emergency_withdrawal`
///   to remove the proposal.
/// * `NoFundsToWithdraw` — nothing left to recover. Use
///   `clear_stale_emergency_withdrawal` to remove the proposal.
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

    // A cancelled or already-withdrawn campaign cannot be executed. The stale
    // proposal is removed by `clear_stale_emergency_withdrawal`. Removing it here
    // would be pointless: this call returns Err, and Soroban reverts its writes (#1491).
    if campaign.is_cancelled() {
        return Err(Error::CampaignNotActive);
    }
    if campaign.funds_withdrawn() {
        return Err(Error::FundsAlreadyWithdrawn);
    }

    let amount = remaining_escrow(env, &campaign, campaign_id)?;
    if amount <= 0 {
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

    // #1482: the recovered escrow leaves the contract, so it stops backing a
    // campaign liability in this token.
    sub_token_liability(env, &get_campaign_token(env, campaign_id), amount);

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
/// Only genuinely stranded tokens may be rescued: `token` must differ from the
/// platform token and must not be on the campaign-currency allowlist
/// (allowlisted tokens may be live campaign escrow).
///
/// #1482: the allowlist alone is not enough. Delisting a token
/// (`set_token_allowed(token, false)`) must never turn the escrow, reserves
/// and revenue pools that campaigns still hold in that token into something
/// rescue can sweep. The contract therefore keeps a per-token liability — the
/// sum of balances owed to campaigns denominated in it — and rescue may only
/// move the balance *above* that figure. Contributor funds are never
/// reachable via this path. Reuses `ValidationFailed` (error enum is at the
/// 50-case XDR cap, so no new variant is introduced).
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
    // #1482: only the part of the balance that exceeds the tokens owed to
    // campaigns in this currency is truly stranded. This holds whether or not
    // the token is still allowlisted, so delisting cannot expose live balances.
    let balance = soroban_sdk::token::Client::new(env, &token)
        .balance(&env.current_contract_address());
    let excess = balance.saturating_sub(crate::storage::get_token_liability(env, &token));
    if amount > excess {
        return Err(Error::ValidationFailed);
    }
    bump_instance_ttl(env);
    soroban_sdk::token::Client::new(env, &token).transfer(
        &env.current_contract_address(),
        &to,
        &amount,
    );
    env.events()
        .publish(("stranded_tokens_rescued", token, to), amount);
    Ok(())
}
