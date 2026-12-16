//! The top-contributor index must never point at a refunded (zero) address.
use super::helpers::*;
use crate::Category;
use soroban_sdk::String;

fn campaign(client: &crate::ProofOfHeartClient<'_>, env: &soroban_sdk::Env, creator: &soroban_sdk::Address) -> u32 {
    client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(env, "Top contributor"),
        String::from_str(env, "Refund must clear the leader"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ))
}

#[test]
fn test_top_contributor_tracks_largest_current_contribution() {
    let (env, _admin, creator, contributor1, contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &2_000);
    token_admin.mint(&contributor2, &2_000);

    let id = campaign(&client, &env, &creator);
    client.verify_campaign(&id);

    client.contribute(&id, &contributor1, &400);
    assert_eq!(client.get_top_contributor(&id), Some((contributor1.clone(), 400)));

    client.contribute(&id, &contributor2, &500);
    assert_eq!(client.get_top_contributor(&id), Some((contributor2.clone(), 500)));
}

#[test]
fn test_top_contributor_is_cleared_after_refund() {
    let (env, _admin, creator, contributor1, contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &2_000);
    token_admin.mint(&contributor2, &2_000);

    let id = campaign(&client, &env, &creator);
    client.verify_campaign(&id);

    client.contribute(&id, &contributor1, &800);
    client.contribute(&id, &contributor2, &200);
    assert_eq!(client.get_top_contributor(&id), Some((contributor1.clone(), 800)));

    client.cancel_campaign(&id);
    client.claim_refund(&id, &contributor1);

    assert_eq!(client.get_contribution(&id, &contributor1), 0);
    let top = client.get_top_contributor(&id);
    assert!(top.is_none() || top.map(|(addr, _)| addr != contributor1).unwrap_or(false));
}

#[test]
fn test_refund_by_non_top_contributor_keeps_leader() {
    let (env, _admin, creator, contributor1, contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &2_000);
    token_admin.mint(&contributor2, &2_000);

    let id = campaign(&client, &env, &creator);
    client.verify_campaign(&id);

    client.contribute(&id, &contributor1, &800);
    client.contribute(&id, &contributor2, &200);

    client.cancel_campaign(&id);
    client.claim_refund(&id, &contributor2);

    assert_eq!(client.get_top_contributor(&id), Some((contributor1.clone(), 800)));
}
