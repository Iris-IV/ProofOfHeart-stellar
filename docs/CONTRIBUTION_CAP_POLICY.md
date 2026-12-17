# Contribution Cap Policy

## Overview

`max_contribution_per_user` defines the maximum aggregate tokens a single account can contribute to a specific campaign. It is enforced as a **lifetime cumulative cap per campaign**.

---

## Policy Rules & Semantics

1. **Lifetime Cumulative Enforcement**:
   - A contributor's total cumulative contribution across all successful `contribute()` calls cannot exceed `max_contribution_per_user`.
   - Subsequent contributions are checked against `previous_lifetime_total + new_amount <= max_contribution_per_user`.
   - Both the campaign-wide cap (`max_contribution_per_user`) and the personal cap (`set_personal_cap`) use **lifetime** as their basis, ensuring consistent behaviour across both mechanisms.

2. **Disabled Cap Semantics (`0`)**:
   - Setting `max_contribution_per_user = 0` disables per-user limits entirely, allowing unlimited contributions per account up to campaign target limits.

3. **Refund Interaction**:
   - Executing `claim_refund()` resets withdrawable contribution balances for failed campaigns, but **does not** erase historical contribution records used for lifetime cap enforcement.
   - This prevents malicious refund/re-contribute looping from exploiting creator-configured per-user limits.
   - Because caps are lifetime-based, `set_personal_cap` also rejects a new cap value below the contributor's current lifetime total.

4. **Partial-Fill Interaction**:
   - When a contribution overshoots the campaign goal, only the accepted portion (the amount that fits within remaining capacity) is counted against the cap.
   - A contributor whose cap would allow the accepted portion will not be rejected even if the full requested amount would exceed the cap.

5. **Anomaly & Burst Guard Thresholds**:
   - **Single-contribution cap (200% of goal)**: A single `contribute()` request whose requested `amount` strictly exceeds `200%` of the campaign's `funding_goal` (`amount * 10_000 > funding_goal * 20_000`) is rejected before partial-fill clamping.
   - **Per-ledger burst limit (10 contributions per ledger above 50% raised)**: Once a campaign's `amount_raised` strictly exceeds `50%` of its `funding_goal` (`amount_raised * 10_000 > funding_goal * 5_000`), at most `10` contributions to that campaign are allowed within the same ledger sequence. At or below `50%` raised, the per-ledger burst counter is skipped. The counter resets on the next ledger.
   - **Error returned**: Both anomaly guard checks return `Error::ContributionRejectedByAnomalyGuard` (code `52`). The contract is **not** paused; only the offending transaction is rejected and rolled back.

---

## Worked Examples

### Example 1: Single Contribution under Cap
- **Cap**: 1,000 XLM
- **Call 1**: User contributes 600 XLM → **SUCCESS** (Lifetime: 600 XLM)
- **Call 2**: User contributes 400 XLM → **SUCCESS** (Lifetime: 1,000 XLM)
- **Call 3**: User contributes 1 XLM → **REJECTED** (`ContributionCapExceeded`)

### Example 2: Partial Fill to Cap Limit
- **Cap**: 500 XLM
- **Call 1**: User attempts 600 XLM → **REJECTED** (`ContributionCapExceeded`)
- **Call 2**: User contributes 500 XLM → **SUCCESS** (Lifetime: 500 XLM)

### Example 3: Cap Disabled (`0`)
- **Cap**: 0 XLM (Disabled)
- **Call 1**: User contributes 5,000 XLM → **SUCCESS**
- **Call 2**: User contributes 50,000 XLM → **SUCCESS**

### Example 4: Partial Fill + Cap (#1440)
- **Cap**: 400 XLM, **Goal remaining**: 300 XLM
- **Call 1**: User requests 500 XLM → accepted portion is 300 XLM (remaining capacity)
- Cap check: 0 (lifetime) + 300 (accepted) = 300 ≤ 400 → **SUCCESS**
- Without the fix, the check would run against 500 (requested), which exceeds the 400 cap, wrongly rejecting the contributor.

---

## Verified Invariant Test Coverage

Refer to `src/tests/test_contribute_caps.rs` for full test suites verifying:
- Single-tx cap exceedance rejection.
- Multi-tx cumulative cap boundary checks.
- Zero-cap unlimited contribution behavior.
- Cap behavior during goal target overflows.
- Partial-fill cap interaction (#1440).
