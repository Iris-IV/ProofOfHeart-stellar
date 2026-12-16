//! A campaign creator must never be able to verify their own campaign.
use super::helpers::*;
use crate::{Category, Error};
use soroban_sdk::{testutils::Address as _, String};

#[test]
fn test_creator_cannot_vote_on_own_campaign() {
    let (env, _admin, creator, _contributor1, _contributor2, _token, token_admin, client) =
        setup_env();
    // The creator holds tokens, so the old code accepted the vote.
    token_admin.mint(&creator, &10_000);

    let id = client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(&env, "Self Verification"),
        String::from_str(&env, "Creator must not verify own cause"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));

    let result = client.try_vote_on_campaign(&id, &creator, &true);
    assert_eq!(result.unwrap_err().unwrap(), Error::NotAuthorized);

    assert_eq!(client.get_approve_votes(&id), 0);
    assert_eq!(client.get_reject_votes(&id), 0);
    assert!(!client.has_voted(&id, &creator));
}

#[test]
fn test_non_creator_voter_still_works() {
    let (env, _admin, creator, contributor1, _contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &10_000);

    let id = client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(&env, "Community Verification"),
        String::from_str(&env, "Regular holders can still vote"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));

    client.vote_on_campaign(&id, &contributor1, &true);
    assert_eq!(client.get_approve_votes(&id), 1);
    assert!(client.has_voted(&id, &contributor1));
}
