//! Regression tests for #1490 (refunds while paused), #1491 (stale emergency
//! proposal cleanup), #1495 (cancellation penalty as debt) and #1496 (milestone
//! fee recipient). Written with the fixes; not run.

extern crate alloc;
use alloc::format;

use super::helpers::*;
use crate::{Category, Error, Milestone, EMERGENCY_WITHDRAWAL_TIMELOCK_SECS};
use soroban_sdk::{vec, Address, String};

fn advance(env: &Env, secs: u64) {
    let now = env.ledger().timestamp();
    env.ledger().with_mut(|li| li.timestamp = now + secs);
}

/// A verified, open campaign with a unique title, plus one contribution.
fn funded_campaign(
    env: &Env,
    client: &ProofOfHeartClient<'_>,
    creator: &Address,
    contributor: &Address,
    token_admin: &TokenAdminClient<'_>,
    amount: i128,
) -> u32 {
    token_admin.mint(contributor, &amount);
    let next_id = client.get_campaign_count() + 1;
    let campaign_id = client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(env, &format!("Regression Campaign {next_id}")),
        String::from_str(env, "Regression fixture"),
        1_000,
        30,
        Category::Learner,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&campaign_id);
    client.contribute(&campaign_id, contributor, &amount);
    campaign_id
}

// ── #1490: refunds stay available while paused ──────────────────────────────

#[test]
fn claim_refund_succeeds_while_paused() {
    let (env, _admin, creator, contributor, _c2, token, token_admin, client) = setup_env();
    let campaign_id = funded_campaign(&env, &client, &creator, &contributor, &token_admin, 300);
    let balance_after_contribution = token.balance(&contributor);

    client.cancel_campaign(&campaign_id);
    client.pause();

    client.claim_refund(&campaign_id, &contributor);

    assert_eq!(
        token.balance(&contributor),
        balance_after_contribution + 300
    );
}

#[test]
fn contribute_is_still_blocked_while_paused() {
    let (env, _admin, creator, contributor, _c2, _token, token_admin, client) = setup_env();
    let campaign_id = funded_campaign(&env, &client, &creator, &contributor, &token_admin, 100);

    client.pause();
    token_admin.mint(&contributor, &100);
    assert_eq!(
        client
            .try_contribute(&campaign_id, &contributor, &100)
            .unwrap_err()
            .unwrap(),
        Error::ContractPaused
    );
}

// ── #1491: stale emergency proposals are removed by the cleanup entrypoint ──

#[test]
fn stale_proposal_is_cleared_after_creator_withdraws() {
    let (env, admin, creator, contributor, _c2, _token, token_admin, client) = setup_env();
    let campaign_id = funded_campaign(&env, &client, &creator, &contributor, &token_admin, 1_000);
    advance(&env, 31 * 86400);
    let recipient = Address::generate(&env);

    client.emergency_withdraw(&admin, &campaign_id, &recipient);
    client.withdraw_funds(&campaign_id);
    advance(&env, EMERGENCY_WITHDRAWAL_TIMELOCK_SECS);

    // Execution refuses because withdraw_funds already cleared the stale proposal.
    assert!(client.get_emergency_withdrawal(&campaign_id).is_none());
    assert_eq!(
        client
            .try_execute_emergency_withdrawal(&admin, &campaign_id)
            .unwrap_err()
            .unwrap(),
        Error::ValidationFailed
    );
}

#[test]
fn clear_refuses_a_proposal_that_is_still_executable() {
    let (env, admin, creator, contributor, _c2, _token, token_admin, client) = setup_env();
    let campaign_id = funded_campaign(&env, &client, &creator, &contributor, &token_admin, 1_000);
    advance(&env, 31 * 86400);
    let recipient = Address::generate(&env);

    client.emergency_withdraw(&admin, &campaign_id, &recipient);
    advance(&env, EMERGENCY_WITHDRAWAL_TIMELOCK_SECS);

    assert_eq!(
        client
            .try_clear_stale_emergency_withdrawal(&admin, &campaign_id)
            .unwrap_err()
            .unwrap(),
        Error::ValidationFailed
    );
    assert!(client.get_emergency_withdrawal(&campaign_id).is_some());
}

// ── #1495: cancellation penalty is a debt, not a wallet pull ────────────────

fn underfunded_campaign(
    env: &Env,
    client: &ProofOfHeartClient<'_>,
    creator: &Address,
    contributor: &Address,
    token_admin: &TokenAdminClient<'_>,
    amount: i128,
) -> u32 {
    token_admin.mint(contributor, &amount);
    let next_id = client.get_campaign_count() + 1;
    let campaign_id = client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(env, &format!("Regression Campaign {next_id}")),
        String::from_str(env, "Regression fixture"),
        amount * 2,
        30,
        Category::Learner,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&campaign_id);
    client.contribute(&campaign_id, contributor, &amount);
    campaign_id
}

#[test]
fn creator_with_zero_balance_can_cancel_and_refunds_are_whole() {
    let (env, admin, creator, contributor, _c2, token, token_admin, client) = setup_env();
    client.set_cancellation_penalty_bps(&admin, &500);
    let campaign_id =
        underfunded_campaign(&env, &client, &creator, &contributor, &token_admin, 1_000);
    let creator_balance = token.balance(&creator);
    assert_eq!(creator_balance, 0);

    // Previously this reverted with insufficient balance, blocking the refund path.
    client.cancel_campaign(&campaign_id);

    // The penalty is owed, so the creator cannot pay it yet and nothing moves.
    assert_eq!(client.settle_penalty_debt(&creator, &token.address), 0);
    assert_eq!(token.balance(&admin), 0);

    // Contributors still receive their full contribution.
    let before = token.balance(&contributor);
    client.claim_refund(&campaign_id, &contributor);
    assert_eq!(token.balance(&contributor), before + 1_000);
}

#[test]
fn creator_settles_penalty_debt_from_its_own_balance() {
    let (env, admin, creator, contributor, _c2, token, token_admin, client) = setup_env();
    client.set_cancellation_penalty_bps(&admin, &500);
    let campaign_id =
        underfunded_campaign(&env, &client, &creator, &contributor, &token_admin, 1_000);
    client.cancel_campaign(&campaign_id);

    // 5% of 1_000 raised is 50 owed.
    token_admin.mint(&creator, &50);
    let admin_before = token.balance(&admin);

    assert_eq!(client.settle_penalty_debt(&creator, &token.address), 50);
    assert_eq!(token.balance(&admin), admin_before + 50);
    assert_eq!(token.balance(&creator), 0);

    // Nothing is owed any more.
    assert_eq!(client.settle_penalty_debt(&creator, &token.address), 0);
}

#[test]
fn settling_is_partial_when_the_creator_balance_is_short() {
    let (env, admin, creator, contributor, _c2, token, token_admin, client) = setup_env();
    client.set_cancellation_penalty_bps(&admin, &500);
    let campaign_id =
        underfunded_campaign(&env, &client, &creator, &contributor, &token_admin, 1_000);
    client.cancel_campaign(&campaign_id);

    token_admin.mint(&creator, &20);
    assert_eq!(client.settle_penalty_debt(&creator, &token.address), 20);

    // The remaining 30 is still owed and is paid once the creator has the funds.
    token_admin.mint(&creator, &30);
    assert_eq!(client.settle_penalty_debt(&creator, &token.address), 30);
}

// ── #1496: milestone fees go to the snapshotted fee recipient ───────────────

#[test]
fn milestone_fee_goes_to_snapshotted_recipient_after_admin_change() {
    let (env, admin, creator, contributor, _c2, token, token_admin, client) = setup_env();
    token_admin.mint(&contributor, &1_000);
    let campaign_id = client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(&env, "Milestone fee snapshot"),
        String::from_str(&env, "Plan is set before the first contribution"),
        1_000,
        30,
        Category::Learner,
        false,
        0,
        0i128,
    ));

    let milestones = vec![
        &env,
        Milestone {
            id: 0,
            description: String::from_str(&env, "Only milestone"),
            payout_bps: 10_000,
            verified: false,
        },
    ];
    client.set_milestones(&campaign_id, &milestones);
    client.verify_campaign(&campaign_id);
    client.contribute(&campaign_id, &contributor, &1_000);
    advance(&env, 31 * 86400);

    // The fee recipient was snapshotted as `admin` on the first contribution.
    let new_admin = Address::generate(&env);
    client.initiate_admin_transfer(&admin, &new_admin);
    client.accept_admin_transfer();
    assert_eq!(client.get_admin(), new_admin);

    client.verify_milestone(&new_admin, &campaign_id, &0);

    let fee_bps = client.get_platform_fee() as i128;
    let expected_fee = (1_000 * fee_bps + 9_999) / 10_000;
    let snapshot_before = token.balance(&admin);
    let new_admin_before = token.balance(&new_admin);

    client.claim_milestone(&campaign_id, &0);

    assert_eq!(token.balance(&admin), snapshot_before + expected_fee);
    assert_eq!(token.balance(&new_admin), new_admin_before);
}
