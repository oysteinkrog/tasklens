use serde::{Deserialize, Serialize};
use tl_model::fleet::{MAX_MINUTES, MAX_PERCENT, MIN_MINUTES};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LowActivity {
    pub cpu_below_pct: u8,
    pub gpu_below_pct: u8,
    pub for_minutes: u8,
    pub exit_margin_pct: u8,
}

impl Default for LowActivity {
    fn default() -> Self {
        Self {
            cpu_below_pct: 20,
            gpu_below_pct: 10,
            for_minutes: 15,
            exit_margin_pct: 5,
        }
    }
}

impl LowActivity {
    pub fn is_valid(self) -> bool {
        (MIN_MINUTES..=MAX_MINUTES).contains(&self.for_minutes)
            && self
                .cpu_below_pct
                .max(self.gpu_below_pct)
                .checked_add(self.exit_margin_pct)
                .is_some_and(|exit| exit <= MAX_PERCENT)
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::Settings;

    #[test]
    fn low_activity_limits() {
        let mut settings: Settings =
            toml::from_str("[fleet.low_activity]\nfor_minutes = 60\ncpu_below_pct = 95").unwrap();
        assert!(settings.clamp().is_empty());
        let low = settings.fleet.low_activity;
        assert_eq!(
            (
                low.cpu_below_pct,
                low.gpu_below_pct,
                low.for_minutes,
                low.exit_margin_pct
            ),
            (95, 10, 60, 5)
        );
        assert!(
            toml::to_string(&settings)
                .unwrap()
                .contains("[fleet.low_activity]")
        );
        settings.fleet.low_activity.for_minutes = 1;
        settings.fleet.low_activity.exit_margin_pct = 0;
        settings.fleet.low_activity.gpu_below_pct = 100;
        settings.fleet.low_activity.cpu_below_pct = 0;
        assert!(settings.clamp().is_empty());
        for field in [
            "for_minutes = 0",
            "for_minutes = 61",
            "cpu_below_pct = 96",
            "gpu_below_pct = 96",
            "exit_margin_pct = 255",
        ] {
            let mut bad: Settings =
                toml::from_str(&format!("[fleet.low_activity]\n{field}")).unwrap();
            assert_eq!(bad.clamp(), ["fleet.low_activity"]);
            assert_eq!(bad.fleet.low_activity, super::LowActivity::default());
        }
        assert!(toml::from_str::<Settings>("[fleet.low_activity]\nexit_margin_pct = -1").is_err());
    }
}
