use super::super::{native_disclosure, ApprovalView};
use anyhow::{ensure, Context as _, Result};
use rand::Rng as _;

/// Two independent cases, two arms. Caps are reserved *before* the first
/// request and never borrowed between arms, even after an early stop.
const ARMS: u64 = 4;
/// Generation reserves >=16 output tokens on both enrolled paths; an exact
/// counted input must contain at least one token. This is necessary only:
/// the real task payloads and successful outputs typically need much more.
const MIN_ARM_TOKENS: u64 = 16 + 1;
/// One count + generation pair for each baseline, at most 32 for each Swarm.
pub(super) const MAX_PAIRS: u64 = 2 * (1 + crate::swarm::BUILTIN_ROLE_PAIRS as u64);

#[derive(Clone, Debug)]
pub struct Limits {
    pub model: String,
    pub tokens: u64,
    pub ceiling_micros: u64,
    /// Operator-confirmed all-in upper price for this exact account/model.
    /// Includes any cache, service and regional rate, not a bill or estimate.
    pub rate_per_million: u64,
    /// Maximum additional charge of *one entire count + generation pair*.
    /// Includes all standalone input-count costs, even token-priced counts
    /// over budget that produce no generation, and any minimum/rounding fees.
    pub pair_fee: u64,
}
impl Limits {
    fn rate_floor(&self) -> Result<u64> {
        // Standard short-context rates, December 2026. These are floors on
        // a conservative user-stated upper tariff, NOT live account prices.
        // A newly supported model requires deliberately reviewing this table.
        match self.model.as_str() {
            "openai/gpt-6.1-terra" => Ok(5_000_000),
            "openai/gpt-6.2-sol" => Ok(10_000_000),
            _ => anyhow::bail!("benchmark requires an explicitly enrolled current openai/model; never substitute a retired or unknown model"),
        }
    }
    pub fn arm_tokens(&self) -> Result<u64> {
        ensure!(
            self.rate_per_million >= self.rate_floor()?,
            "all-in upper tariff is below the model's published standard upper token rate"
        );
        ensure!(
            self.tokens <= 512_000 && self.ceiling_micros > 0,
            "choose at most 512000 whole-experiment tokens and a positive total micro-USD cap"
        );
        let fixed = MAX_PAIRS
            .checked_mul(self.pair_fee)
            .context("fixed charge upper bound overflow")?;
        let variable = self
            .ceiling_micros
            .checked_sub(fixed)
            .context("total cap cannot cover all count/generation fixed fees")?;
        let affordable = u128::from(variable) * 1_000_000 / u128::from(self.rate_per_million);
        let per = self
            .tokens
            .min(u64::try_from(affordable).unwrap_or(u64::MAX))
            / ARMS;
        ensure!(
            per >= MIN_ARM_TOKENS,
            "total money or token cap is too small: each of four arms needs at least 17 tokens after fees (16 reserved output plus a positive input); no count request"
        );
        Ok(per)
    }
    pub(super) fn upper_micros(&self, per: u64) -> u128 {
        (u128::from(per) * u128::from(ARMS) * u128::from(self.rate_per_million)).div_ceil(1_000_000)
            + u128::from(MAX_PAIRS) * u128::from(self.pair_fee)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Case {
    pub(super) id: &'static str,
    pub(super) prompt: &'static str,
    pub(super) seed: &'static str,
    pub(super) vectors: &'static str,
}
pub(super) const FILE: &str = "logic.js";
pub(super) const CASES: [Case; 2] = [
    Case {
        id: "sum-even",
        prompt: "Fix logic.js: this synchronous pure JS arrow function receives a JSON string encoding an array of integers. Return a JSON string encoding the sum of the even values, including negative evens. Empty arrays sum to zero.",
        seed: "raw => JSON.stringify(JSON.parse(raw).filter(n => n > 0 && n % 2 === 0).reduce((v,n) => v+n, 0))\n",
        vectors: r#"[{"input":[-4,6,1],"expected":2},{"input":[],"expected":0},{"input":[-2,-2,3],"expected":-4}]"#,
    },
    Case {
        id: "first-present",
        prompt: "Fix logic.js: this synchronous pure JS arrow function receives a JSON string encoding an array. Return a JSON string encoding the first non-null element, preserving zero, false and empty strings. Return JSON null when no element qualifies.",
        seed: "raw => JSON.stringify(JSON.parse(raw).find(x => x) ?? null)\n",
        vectors: r#"[{"input":[null,0,2],"expected":0},{"input":[false,true],"expected":false},{"input":[],"expected":null},{"input":["","later"],"expected":""}]"#,
    },
];

pub(super) struct ExperimentView {
    pub(super) lines: Vec<String>,
    code: String,
}
impl ExperimentView {
    pub(super) fn new(limits: &Limits, per: u64, profile: &str) -> Self {
        let mut lines = vec![
            "Fixed OMS regression comparison: two synthetic cases, one counted Worker vs. normal Swarm on equal inputs.".into(),
            format!("One existing selected native profile: {} / exact requested model {} (an API alias can change; not an immutable snapshot).", native_disclosure::quoted_path_text(profile), limits.model),
            "The single-agent baseline is one OMS private-project Worker attempt, not unrestricted oms exec. It has no coordinator, reviewer, repair, shell or export.".into(),
            "Swarm uses normal planning, independent review and local checks, max 2 agents/2 rounds. No original repository, fallback, automatic HTTP retry, patch export or other provider.".into(),
            format!("{} whole-trial token ceiling; {} tokens reserved per arm (4 non-transferable slots). At most {} count + generation pairs in total.",limits.tokens,per,MAX_PAIRS),
            format!("Upper charge {} micro-USD, within your {} micro-USD cap, IF your confirmed all-in tariff covers every token at <= {} micro-USD/million and every pair's extra fees (including the entire count request, even if generation is refused) at <= {} micro-USD. This is not an account spending limit or invoice guarantee.", limits.upper_micros(per),limits.ceiling_micros,limits.rate_per_million,limits.pair_fee),
            "Do not approve if your provider/account terms, maximum count-only cost (including token-priced counts), taxes, minimums or possible surcharges are unknown or higher. Each exact model payload is approved again before dispatch.".into(),
            "Each arm uses a fresh private copy of the following public synthetic source. Expected vectors are local to the checker. Only role-scoped task, source, plan, diff and relevant check evidence may be sent.".into(),
        ];
        for case in CASES {
            lines.push(format!("Case {}: {}", case.id, case.prompt));
            lines.push(format!(
                "Initial {}: {}",
                FILE,
                native_disclosure::quoted_path_text(case.seed)
            ));
            lines.push(format!("Local acceptance: {}", case.vectors));
        }
        Self {
            lines,
            code: format!("{:07}", rand::thread_rng().gen_range(0..10_000_000u32)),
        }
    }
}
impl ApprovalView for ExperimentView {
    fn lines(&self) -> Vec<String> {
        self.lines.clone()
    }
    fn code(&self) -> &str {
        &self.code
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Limits {
        Limits {
            model: "openai/gpt-6.1-terra".into(),
            tokens: 10_000,
            ceiling_micros: 12_345,
            rate_per_million: 5_000_000,
            pair_fee: 12,
        }
    }
    #[test]
    fn impossible_generation_is_denied_even_when_the_limit_is_monetary() {
        let sample = Limits {
            model: "openai/gpt-6.1-terra".into(),
            tokens: 400,
            ceiling_micros: 4000,
            rate_per_million: 10_000_000,
            pair_fee: 2,
        };
        // Reserve 2 x 66 extra fee micro-dollars before splitting the rest.
        for (tokens, ceiling_micros) in [(64, 4000), (67, 4000), (400, 772), (400, 811)] {
            let impossible = Limits {
                tokens,
                ceiling_micros,
                ..sample.clone()
            };
            assert!(impossible
                .arm_tokens()
                .unwrap_err()
                .to_string()
                .contains("no count request"));
        }
        for (tokens, ceiling_micros) in [(68, 4000), (400, 812)] {
            let possible = Limits {
                tokens,
                ceiling_micros,
                ..sample.clone()
            };
            assert_eq!(possible.arm_tokens().unwrap(), 17);
        }
    }

    #[test]
    fn total_cap_includes_all_four_arms_fixed_fees_and_floors_remaining_tokens() {
        let limits = sample();
        let per = limits.arm_tokens().unwrap();
        assert_eq!(per, 577);
        assert!(limits.upper_micros(per) <= u128::from(limits.ceiling_micros));
        assert!(limits.upper_micros(per + 1) > u128::from(limits.ceiling_micros));
        for limits in [
            Limits {
                model: "openai/gpt-5-mini-2025-08-07".into(),
                ..sample()
            },
            Limits {
                rate_per_million: 0,
                ..sample()
            },
            Limits {
                pair_fee: u64::MAX,
                ..sample()
            },
            Limits {
                ceiling_micros: 800,
                ..sample()
            },
        ] {
            assert!(limits.arm_tokens().is_err());
        }
    }
}
