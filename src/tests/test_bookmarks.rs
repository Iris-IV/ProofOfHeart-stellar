//! Cancelled bookmarks must not consume a wallet's save quota.
use super::helpers::*;
use crate::{Category, Error};
use soroban_sdk::{String, Vec};

fn create_campaign(
    client: &crate::ProofOfHeartClient<'_>,
    env: &soroban_sdk::Env,
    creator: &soroban_sdk::Address,
) -> u32 {
    client.create_campaign(&make_params(
        creator.clone(),
        String::from_str(env, "Bookmark target"),
        String::from_str(env, "Lazy prune test"),
        1,
        30,
        Category::Learner,
        false,
        0,
        0i128,
    ))
}

#[test]
fn test_cancelled_bookmarks_do_not_count_toward_limit() {
    let (env, _admin, creator, wallet, _contributor2, _token, _token_admin, client) = setup_env();
    // This test deliberately creates more than 50 campaigns to exercise a full
    // bookmark list; the regular simulation budget is otherwise exhausted by
    // the setup rather than by the bookmark logic under test.
    env.budget().reset_unlimited();

    // Fill the wallet with the maximum number of bookmarks.
    let mut ids = Vec::new(&env);
    for _ in 0..50 {
        let id = create_campaign(&client, &env, &creator);
        client.save_campaign(&wallet, &id);
        ids.push_back(id);
    }
    assert_eq!(client.get_saved(&wallet).len(), 50);

    // One of the saved campaigns is cancelled, leaving 49 live bookmarks.
    let cancelled_id = ids.get(7).unwrap();
    client.cancel_campaign(&cancelled_id);
    assert_eq!(client.get_saved(&wallet).len(), 49);
    assert!(!client.get_saved(&wallet).contains(&cancelled_id));

    // A new campaign can be saved even though the raw list was full.
    let replacement = create_campaign(&client, &env, &creator);
    client.save_campaign(&wallet, &replacement);
    let saved = client.get_saved(&wallet);
    assert_eq!(saved.len(), 50);
    assert!(saved.contains(&replacement));
    assert!(!saved.contains(&cancelled_id));

    // With 50 live bookmarks the limit is enforced again.
    let extra = create_campaign(&client, &env, &creator);
    let result = client.try_save_campaign(&wallet, &extra);
    assert_eq!(result.unwrap_err().unwrap(), Error::BookmarkLimitReached);
}

#[test]
fn test_prune_bookmarks_for_campaign_removes_dead_id() {
    let (env, _admin, creator, wallet, _contributor2, _token, _token_admin, client) = setup_env();

    let id = create_campaign(&client, &env, &creator);
    client.save_campaign(&wallet, &id);
    client.cancel_campaign(&id);

    client.prune_bookmarks_for_campaign(&wallet, &id);
    assert_eq!(client.get_saved(&wallet).len(), 0);
}
