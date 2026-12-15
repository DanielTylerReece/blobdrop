use serde::{Deserialize, Serialize};

/// Online access tiers offered for uploads. Archive is deliberately absent:
/// an archived blob is offline, so its public link would not work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    #[default]
    Hot,
    Cool,
    Cold,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Hot, Tier::Cool, Tier::Cold];

    /// Value of the `x-ms-access-tier` header and the name shown in the UI.
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Hot => "Hot",
            Tier::Cool => "Cool",
            Tier::Cold => "Cold",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_round_trips_through_toml() {
        #[derive(Serialize, Deserialize)]
        struct W {
            t: Tier,
        }
        let s = toml::to_string(&W { t: Tier::Cold }).unwrap();
        assert_eq!(s.trim(), "t = \"cold\"");
        assert_eq!(toml::from_str::<W>(&s).unwrap().t, Tier::Cold);
    }

    #[test]
    fn header_values_match_azure() {
        let v: Vec<_> = Tier::ALL.iter().map(|t| t.as_str()).collect();
        assert_eq!(v, ["Hot", "Cool", "Cold"]);
    }
}
