extern crate alloc;

use super::helpers::*;
use crate::{
    admin::{migrate_with_steps, MigrationStep},
    storage::{get_platform_fee, get_version, set_platform_fee, set_version},
    Error, CONTRACT_VERSION,
};
use soroban_sdk::{Env, Symbol};

#[test]
fn test_migrate_from_v1_to_v2() {
    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    // Simulate an older contract at version 1
    env.as_contract(&client.address, || {
        set_version(&env, 1);
    });

    // Verify that get_version returns 1 before migration
    let version_before = client.get_version();
    assert_eq!(version_before, 1);

    // Perform migration with correct expected old version
    client.migrate(&admin, &1);

    // Verify that get_version returns the new version after migration
    let version_after = client.get_version();
    assert_eq!(version_after, CONTRACT_VERSION);
    assert_eq!(version_after, 2);
}

#[test]
fn test_migrate_rejects_wrong_expected_version() {
    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    // Simulate an older contract at version 1
    env.as_contract(&client.address, || {
        set_version(&env, 1);
    });

    // Attempt migration with wrong expected version
    let result = client.try_migrate(&admin, &2);
    assert_eq!(result.unwrap_err().unwrap(), Error::VersionMismatch);

    // Version should remain unchanged
    let version_after = client.get_version();
    assert_eq!(version_after, 1);
}

#[test]
fn test_migrate_runs_fake_v1_to_v2_step_and_orders_steps() {
    fn fake_v1_to_v2(env: &Env) -> Result<(), Error> {
        // Transform stored fee from 300 -> 450 and record step order marker.
        let fee = get_platform_fee(env);
        set_platform_fee(env, fee + 150);
        env.storage()
            .instance()
            .set(&Symbol::new(env, "mig_order"), &12u32);
        Ok(())
    }

    fn fake_v2_to_v3(env: &Env) -> Result<(), Error> {
        let prev: u32 = env
            .storage()
            .instance()
            .get(&Symbol::new(env, "mig_order"))
            .unwrap_or(0);
        assert_eq!(prev, 12u32);
        env.storage()
            .instance()
            .set(&Symbol::new(env, "mig_order"), &123u32);
        Ok(())
    }

    const STEPS: &[MigrationStep] = &[
        MigrationStep {
            from_version: 2,
            to_version: 3,
            run: fake_v2_to_v3,
        },
        MigrationStep {
            from_version: 1,
            to_version: 2,
            run: fake_v1_to_v2,
        },
    ];

    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    env.as_contract(&client.address, || {
        set_version(&env, 1);
        migrate_with_steps(&env, admin.clone(), 1, 3, STEPS).unwrap();
        assert_eq!(get_version(&env), 3);
        assert_eq!(get_platform_fee(&env), 450);
        let order: u32 = env
            .storage()
            .instance()
            .get(&Symbol::new(&env, "mig_order"))
            .unwrap();
        assert_eq!(order, 123u32);
    });
}

#[test]
fn test_migrate_refuses_unregistered_step() {
    fn fake_v1_to_v2(_env: &Env) -> Result<(), Error> {
        Ok(())
    }

    const ONLY_V1_TO_V2: &[MigrationStep] = &[MigrationStep {
        from_version: 1,
        to_version: 2,
        run: fake_v1_to_v2,
    }];

    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    env.as_contract(&client.address, || {
        set_version(&env, 1);
        let res_empty = migrate_with_steps(&env, admin.clone(), 1, 2, &[]);
        assert_eq!(res_empty, Err(Error::ValidationFailed));
        assert_eq!(get_version(&env), 1);

        let res_missing_hop = migrate_with_steps(&env, admin.clone(), 1, 3, ONLY_V1_TO_V2);
        assert_eq!(res_missing_hop, Err(Error::ValidationFailed));
        assert_eq!(get_version(&env), 1);
    });
}

#[test]
fn test_migrate_rejects_non_admin() {
    let (env, _admin, creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    // Simulate an older contract at version 1
    env.as_contract(&client.address, || {
        set_version(&env, 1);
    });

    // Attempt migration with non-admin address
    let result = client.try_migrate(&creator, &1);
    assert_eq!(result.unwrap_err().unwrap(), Error::NotAuthorized);

    // Version should remain unchanged
    let version_after = client.get_version();
    assert_eq!(version_after, 1);
}

#[test]
fn test_migrate_runs_fake_v1_to_v2_step_and_orders_steps() {
    fn fake_v1_to_v2(env: &Env) -> Result<(), Error> {
        // Transform stored fee from 300 -> 450 and record step order marker.
        let fee = get_platform_fee(env);
        set_platform_fee(env, fee + 150);
        env.storage()
            .instance()
            .set(&Symbol::new(env, "mig_order"), &12u32);
        Ok(())
    }

    fn fake_v2_to_v3(env: &Env) -> Result<(), Error> {
        let prev: u32 = env
            .storage()
            .instance()
            .get(&Symbol::new(env, "mig_order"))
            .unwrap_or(0);
        assert_eq!(prev, 12u32);
        env.storage()
            .instance()
            .set(&Symbol::new(env, "mig_order"), &123u32);
        Ok(())
    }

    const STEPS: &[MigrationStep] = &[
        MigrationStep {
            from_version: 2,
            to_version: 3,
            run: fake_v2_to_v3,
        },
        MigrationStep {
            from_version: 1,
            to_version: 2,
            run: fake_v1_to_v2,
        },
    ];

    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    env.as_contract(&client.address, || {
        set_version(&env, 1);
        migrate_with_steps(&env, admin.clone(), 1, 3, STEPS).unwrap();
        assert_eq!(get_version(&env), 3);
        assert_eq!(get_platform_fee(&env), 450);
        let order: u32 = env
            .storage()
            .instance()
            .get(&Symbol::new(&env, "mig_order"))
            .unwrap();
        assert_eq!(order, 123u32);
    });
}

#[test]
fn test_migrate_refuses_unregistered_step() {
    fn fake_v1_to_v2(_env: &Env) -> Result<(), Error> {
        Ok(())
    }

    const ONLY_V1_TO_V2: &[MigrationStep] = &[MigrationStep {
        from_version: 1,
        to_version: 2,
        run: fake_v1_to_v2,
    }];

    let (env, admin, _creator, _contributor1, _contributor2, _token, _token_admin, client) =
        setup_env();

    env.as_contract(&client.address, || {
        set_version(&env, 1);
        let res_empty = migrate_with_steps(&env, admin.clone(), 1, 2, &[]);
        assert_eq!(res_empty, Err(Error::ValidationFailed));
        assert_eq!(get_version(&env), 1);

        let res_missing_hop = migrate_with_steps(&env, admin.clone(), 1, 3, ONLY_V1_TO_V2);
        assert_eq!(res_missing_hop, Err(Error::ValidationFailed));
        assert_eq!(get_version(&env), 1);
    });
}
