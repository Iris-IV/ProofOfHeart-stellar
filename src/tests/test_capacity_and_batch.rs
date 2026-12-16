//! Funding-goal capacity is enforced on every contribution path.
use super::helpers::*;
use crate::{Category, ContributionItem, Error};
use soroban_sdk::testutils::Events;
use soroban_sdk::{vec, String, TryFromVal};

fn has_event(env: &soroban_sdk::Env, topic: &str) -> bool {
    let expected = String::from_str(env, topic);
    env.events().all().iter().any(|(_, topics, _)| {
        topics
            .get(0)
            .and_then(|v| String::try_from_val(env, &v).ok())
            .map(|s| s == expected)
            .unwrap_or(false)
    })
}

fn last_event_data(env: &soroban_sdk::Env, topic: &str) -> Option<i128> {
    let expected = String::from_str(env, topic);
    let mut found = None;
    for (_, topics, data) in env.events().all().iter() {
        let matches = topics
            .get(0)
            .and_then(|v| String::try_from_val(env, &v).ok())
            .map(|s| s == expected)
            .unwrap_or(false);
        if matches {
            found = i128::try_from_val(env, &data).ok();
        }
    }
    found
}

#[test]
fn test_contribute_clamps_to_remaining_goal_and_refunds_surplus() {
    let (env, _admin, creator, contributor1, contributor2, token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &5000);
    token_admin.mint(&contributor2, &5000);

    let id = client.create_campaign(&make_params(
        creator,
        String::from_str(&env, "Capacity"),
        String::from_str(&env, "Clamp to remaining goal"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&id);

    client.contribute(&id, &contributor1, &600);
    // Only 400 of the requested 700 fits under the 1_000 goal.
    client.contribute(&id, &contributor2, &700);

    assert_eq!(client.get_campaign(&id).amount_raised, 1_000);
    assert_eq!(client.get_contribution(&id, &contributor1), 600);
    assert_eq!(client.get_contribution(&id, &contributor2), 400);
    // The unaccepted 300 never left the contributor's wallet.
    assert_eq!(token.balance(&contributor2), 4_600);
    assert_eq!(token.balance(&client.address), 1_000);
    assert_eq!(last_event_data(&env, "contribution_made"), Some(400));
    assert_eq!(last_event_data(&env, "contribution_refunded"), Some(300));
    assert!(has_event(&env, "contribution_refunded"));
}

#[test]
fn test_contribute_to_reached_goal_returns_funding_goal_reached() {
    let (env, _admin, creator, contributor1, contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &5_000);
    token_admin.mint(&contributor2, &5_000);

    let id = client.create_campaign(&make_params(
        creator,
        String::from_str(&env, "Already Funded"),
        String::from_str(&env, "No more capacity"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&id);

    client.contribute(&id, &contributor1, &1_000);
    // This would trigger the large-contribution auto-pause rule if the goal
    // capacity check did not run first.
    let result = client.try_contribute(&id, &contributor2, &3_000);
    assert_eq!(result.unwrap_err().unwrap(), Error::FundingGoalReached);
    assert_eq!(client.get_campaign(&id).amount_raised, 1_000);
}

#[test]
fn test_batch_item_overshooting_goal_is_accepted_only_up_to_goal() {
    let (env, _admin, creator, contributor1, contributor2, token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &5_000);
    token_admin.mint(&contributor2, &5_000);

    let id = client.create_campaign(&make_params(
        creator,
        String::from_str(&env, "Batch Capacity"),
        String::from_str(&env, "Batches obey the goal too"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&id);

    let items = vec![
        &env,
        ContributionItem {
            campaign_id: id,
            contributor: contributor1.clone(),
            amount: 600,
        },
        ContributionItem {
            campaign_id: id,
            contributor: contributor2.clone(),
            amount: 700,
        },
    ];
    let (accepted, refunded) = client.apply_batch_contribution(&items);
    assert_eq!(accepted, 2);
    assert_eq!(refunded, 300);

    assert_eq!(client.get_campaign(&id).amount_raised, 1_000);
    assert_eq!(client.get_contribution(&id, &contributor2), 400);
    assert_eq!(token.balance(&contributor2), 4_600);
    assert_eq!(token.balance(&client.address), 1_000);
}

#[test]
fn test_batch_item_for_reached_goal_returns_funding_goal_reached() {
    let (env, _admin, creator, contributor1, contributor2, _token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &5_000);
    token_admin.mint(&contributor2, &5_000);

    let id = client.create_campaign(&make_params(
        creator,
        String::from_str(&env, "Batch Reached"),
        String::from_str(&env, "Batch must reject funded campaigns"),
        1_000,
        30,
        Category::Educator,
        false,
        0,
        0i128,
    ));
    client.verify_campaign(&id);
    client.contribute(&id, &contributor1, &1_000);

    let items = vec![
        &env,
        ContributionItem {
            campaign_id: id,
            contributor: contributor2.clone(),
            // This would trigger the large-contribution auto-pause rule if the
            // goal capacity check did not run first.
            amount: 3_000,
        },
    ];
    let result = client.try_apply_batch_contribution(&items);
    assert_eq!(result.unwrap_err().unwrap(), Error::FundingGoalReached);
    assert_eq!(client.get_campaign(&id).amount_raised, 1_000);
}

#[test]
fn test_contribute_and_batch_contribute_produce_identical_state() {
    let (env, _admin, creator, contributor1, _contributor2, token, token_admin, client) =
        setup_env();
    token_admin.mint(&contributor1, &3_000);

    let make_campaign = |title: &str, id_hint: &str| {
        client.create_campaign(&make_params(
            creator.clone(),
            String::from_str(&env, title),
            String::from_str(&env, id_hint),
            1_000,
            30,
            Category::Educator,
            false,
            0,
            0i128,
        ))
    };

    let single_id = make_campaign("Single", "contribute path");
    let batch_id = make_campaign("Batch", "batch path");
    client.verify_campaign(&single_id);
    client.verify_campaign(&batch_id);

    // Same requested amount (overshooting the goal) through both paths.
    client.contribute(&single_id, &contributor1, &1_200);
    let items = vec![
        &env,
        ContributionItem {
            campaign_id: batch_id,
            contributor: contributor1.clone(),
            amount: 1_200,
        },
    ];
    let (accepted, refunded) = client.batch_contribute(&items);
    assert_eq!(accepted, 1);
    assert_eq!(refunded, 200);

    let single = client.get_campaign(&single_id);
    let batch = client.get_campaign(&batch_id);
    assert_eq!(single.amount_raised, batch.amount_raised);
    assert_eq!(single.amount_raised, 1_000);

    assert_eq!(
        client.get_contribution(&single_id, &contributor1),
        client.get_contribution(&batch_id, &contributor1)
    );
    assert_eq!(
        client.get_lifetime_contribution(&single_id, &contributor1),
        client.get_lifetime_contribution(&batch_id, &contributor1)
    );
    assert_eq!(
        client.get_total_contributors_count(&single_id),
        client.get_total_contributors_count(&batch_id)
    );
    assert_eq!(
        client.get_top_contributor(&single_id),
        client.get_top_contributor(&batch_id)
    );

    // Both paths took exactly 1_000 tokens from the same wallet.
    assert_eq!(token.balance(&contributor1), 1_000);
    assert_eq!(token.balance(&client.address), 2_000);
    assert_eq!(client.get_total_raised_global(), 2_000);
}
