// Regression coverage for #1482: `rescue_stranded_tokens` must never move
// funds that campaigns are owed — even after the token has been delisted — and
// delisting itself must not be a way to expose those balances.
#![allow(deprecated)]

use super::helpers::*;
use crate::{Category, CreateCampaignParams, Error};

fn second_currency<'a>(
    env: &soroban_sdk::Env,
    admin: &Address,
    client: &ProofOfHeartClient<'a>,
) -> (Address, TokenClient<'a>, TokenAdminClient<'a>) {
    let addr = env.register_stellar_asset_contract(admin.clone());
    client.set_token_allowed(&addr, &true);
    (
        addr.clone(),
        TokenClient::new(env, &addr),
        TokenAdminClient::new(env, &addr),
    )
}

fn params(env: &soroban_sdk::Env, creator: &Address, title: &str) -> CreateCampaignParams {
    CreateCampaignParams {
        creator: creator.clone(),
        title: String::from_str(env, title),
        description: String::from_str(env, "Pinned currency campaign"),
        funding_goal: 5_000,
        duration_days: 30,
        category: Category::Learner,
        has_revenue_sharing: false,
        revenue_share_percentage: 0,
        max_contribution_per_user: 0i128,
    }
}

/// Delisting a token that campaigns still hold balances in is allowed — those
/// campaigns must keep working — but the escrow stays untouchable: the rescue
/// path refuses anything up to the per-token liability.
#[test]
fn delisting_a_token_with_campaign_balances_keeps_them_protected() {
    let (env, admin, creator, contributor, _, _platform, _platform_admin, client) = setup_env();
    let (usdc, usdc_token, usdc_admin) = second_currency(&env, &admin, &client);

    let id = client.create_campaign_with_token(&params(&env, &creator, "USDC"), &usdc);
    client.verify_campaign(&id);
    usdc_admin.mint(&contributor, &1_000);
    client.contribute(&id, &contributor, &1_000);

    // The campaign's escrow is owed in USDC; delisting stops new campaigns but
    // leaves the funding campaign alone, and can never expose its balance.
    client.set_token_allowed(&usdc, &false);
    assert!(!client.is_token_allowed(&usdc));
    assert_eq!(client.get_campaign_token(&id), usdc);

    assert_eq!(
        client.try_rescue_stranded_tokens(&admin, &usdc, &admin, &1_000),
        Err(Ok(Error::ValidationFailed))
    );
    assert_eq!(usdc_token.balance(&client.address), 1_000);

    // Once the campaign is cancelled and every contribution refunded the
    // balance is owed to nobody, so the token can be delisted and the (now
    // empty) balance is no longer held back.
    client.admin_cancel_campaign(&admin, &id, &String::from_str(&env, "cleanup"));
    client.claim_refund(&id, &contributor);
    assert_eq!(usdc_token.balance(&contributor), 1_000);
    assert_eq!(usdc_token.balance(&client.address), 0);
}

/// The exact #1482 exploit: a token delisted while nothing was owed in it later
/// receives escrow. Rescue must still refuse to move it, because the contract
/// now holds it on a campaign's behalf.
#[test]
fn rescue_cannot_sweep_escrow_held_for_a_delisted_token() {
    let (env, admin, creator, contributor, _, _platform, _platform_admin, client) = setup_env();
    let (usdc, usdc_token, usdc_admin) = second_currency(&env, &admin, &client);

    let id = client.create_campaign_with_token(&params(&env, &creator, "USDC"), &usdc);
    client.verify_campaign(&id);

    // No balances owed yet, so delisting succeeds.
    client.set_token_allowed(&usdc, &false);
    assert!(!client.is_token_allowed(&usdc));

    // The campaign still accepts its pinned currency after delisting.
    usdc_admin.mint(&contributor, &1_000);
    client.contribute(&id, &contributor, &1_000);
    assert_eq!(usdc_token.balance(&client.address), 1_000);

    // Every token in the contract is owed to the campaign: nothing is stranded.
    assert_eq!(
        client.try_rescue_stranded_tokens(&admin, &usdc, &admin, &1_000),
        Err(Ok(Error::ValidationFailed))
    );
    assert_eq!(
        client.try_rescue_stranded_tokens(&admin, &usdc, &admin, &1),
        Err(Ok(Error::ValidationFailed))
    );
    assert_eq!(usdc_token.balance(&client.address), 1_000);
    assert_eq!(usdc_token.balance(&admin), 0);

    // Clearing the liability (here by refunding the cancelled campaign) does
    // not retroactively make the escrow rescueable while someone still owns it.
    client.admin_cancel_campaign(&admin, &id, &String::from_str(&env, "fraud"));
    client.claim_refund(&id, &contributor);
    assert_eq!(usdc_token.balance(&contributor), 1_000);
}

/// Only the part of the balance above what campaigns are owed may be rescued,
/// so a stray transfer on top of live escrow is still recoverable.
#[test]
fn rescue_may_recover_only_the_excess_over_campaign_liabilities() {
    let (env, admin, creator, contributor, _, _platform, _platform_admin, client) = setup_env();
    let (usdc, usdc_token, usdc_admin) = second_currency(&env, &admin, &client);

    let id = client.create_campaign_with_token(&params(&env, &creator, "USDC"), &usdc);
    client.verify_campaign(&id);
    client.set_token_allowed(&usdc, &false);

    usdc_admin.mint(&contributor, &1_000);
    client.contribute(&id, &contributor, &1_000);

    // Someone sends 500 USDC to the contract by mistake: 1000 is owed to the
    // campaign, 500 is genuinely stranded.
    usdc_admin.mint(&client.address, &500);
    assert_eq!(usdc_token.balance(&client.address), 1_500);

    // One unit past the excess is refused.
    assert_eq!(
        client.try_rescue_stranded_tokens(&admin, &usdc, &admin, &501),
        Err(Ok(Error::ValidationFailed))
    );

    client.rescue_stranded_tokens(&admin, &usdc, &admin, &500);
    assert_eq!(usdc_token.balance(&admin), 500);
    assert_eq!(usdc_token.balance(&client.address), 1_000);

    // The remaining 1000 is exactly the campaign's liability: untouchable.
    assert_eq!(
        client.try_rescue_stranded_tokens(&admin, &usdc, &admin, &1),
        Err(Ok(Error::ValidationFailed))
    );
}
