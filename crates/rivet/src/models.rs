//! The models that an AI provider offers for refining drafts, and which one a person chose.
//!
//! Each provider says which models it has and how hard each one can think, so a new model appears
//! in Preferences without a new version of Rivet. This module only reads those lists and the choice.
//! It has no IO: [`crate::providers`] asks for the lists.

use serde::{Deserialize, Serialize};

/// How hard a model thinks before it answers. More effort is slower and uses more of a person's
/// limits or credit.
///
/// The variants are in order, so the derived `Ord` puts the lowest effort first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// The quickest answer.
    Low,
    /// Between quick and careful.
    Medium,
    /// Careful.
    High,
    /// More careful than most models need.
    XHigh,
    /// As careful as the model can be.
    Max,
}

impl Effort {
    /// Every effort, lowest first.
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    /// What Preferences calls it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "Extra high",
            Self::Max => "Maximum",
        }
    }

    /// The name that every provider uses for it. It also names the options in Preferences.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Reads a provider's name for an effort. `None` for one that Rivet doesn't offer, such as the
    /// efforts of Codex that start other agents or work for hours.
    #[must_use]
    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effort| effort.slug() == slug)
    }
}

/// A model that a provider offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// The provider's own name for it, such as `claude-opus-5-5`.
    pub id: String,
    /// What people call it.
    pub label: String,
    /// The efforts that it accepts, lowest first. Empty when its effort can't be chosen.
    pub efforts: Vec<Effort>,
}

/// The model and the effort that a person chose for one provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Choice {
    /// The model's [`Model::id`]. `None` leaves the choice to the provider's command-line tool.
    #[serde(default)]
    pub model: Option<String>,
    /// How hard the model thinks. `None` when that model has no effort to choose.
    #[serde(default)]
    pub effort: Option<Effort>,
}

impl Choice {
    /// Changes to `model`, or to the provider's default for `None`.
    ///
    /// The effort stays when the model accepts it. Otherwise it becomes the model's lowest one,
    /// because a short draft needs little thinking.
    pub fn pick(&mut self, model: Option<&Model>) {
        // `and_then` leaves `None` for no model and also for a model without efforts.
        self.effort = model.and_then(|model| {
            // `filter` keeps the old effort only when the new model has it.
            self.effort.filter(|effort| model.efforts.contains(effort)).or_else(|| model.efforts.first().copied())
        });
        self.model = model.map(|model| model.id.clone());
    }
}

/// What is known about the models of a provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Catalog {
    /// Nobody has asked yet.
    #[default]
    Unknown,
    /// The provider is being asked.
    Loading,
    /// The models that it offers, in its own order.
    Ready(Vec<Model>),
    /// It couldn't be found out. Holds a sentence for people that says why.
    Failed(String),
}

impl Catalog {
    /// The models that are known. Empty unless the provider answered.
    #[must_use]
    pub fn models(&self) -> &[Model] {
        match self {
            Self::Ready(models) => models,
            Self::Unknown | Self::Loading | Self::Failed(_) => &[],
        }
    }

    /// The model called `id`, if the provider offers it.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&Model> {
        self.models().iter().find(|model| model.id == id)
    }
}

/// The list that Codex prints. Fields that Rivet doesn't use are left out, and ignored.
#[derive(Debug, Deserialize)]
struct CodexList {
    /// Every model that Codex knows, best first.
    models: Vec<CodexModel>,
}

/// One model in [`CodexList`].
#[derive(Debug, Deserialize)]
struct CodexModel {
    /// What the `--model` option takes.
    slug: String,
    /// What people call it.
    display_name: String,
    /// `list` when Codex shows the model to people. Others are for its own use.
    #[serde(default)]
    visibility: String,
    /// The efforts that it accepts.
    #[serde(default)]
    supported_reasoning_levels: Vec<CodexEffort>,
}

/// One effort of a [`CodexModel`].
#[derive(Debug, Deserialize)]
struct CodexEffort {
    /// Its name, such as `low`.
    effort: String,
}

/// Reads the JSON that `codex debug models` prints. `None` when it isn't a list of models.
#[must_use]
pub fn read_codex(output: &str) -> Option<Vec<Model>> {
    let list: CodexList = serde_json::from_str(output).ok()?;
    let shown = list.models.into_iter().filter(|model| model.visibility == "list").map(|model| {
        let mut efforts: Vec<Effort> =
            model.supported_reasoning_levels.iter().filter_map(|level| Effort::from_slug(&level.effort)).collect();
        efforts.sort_unstable();
        Model { id: model.slug, label: model.display_name, efforts }
    });
    // An empty list can't be chosen from, so it counts as no answer.
    Some(shown.collect()).filter(|models: &Vec<Model>| !models.is_empty())
}

/// Reads the lines that `agy models` prints: an ID, a tab and a label. `None` when there are none.
///
/// Antigravity lists a model once for each effort, such as `gemini-4-neon-low` and
/// `Gemini Neon (Low)`. Those lines become one [`Model`], and [`antigravity_id`] makes the ID again.
#[must_use]
pub fn read_antigravity(output: &str) -> Option<Vec<Model>> {
    let mut models: Vec<Model> = Vec::new();
    // A line without a tab is a message, such as "Fetching available models...".
    for (id, label) in output.lines().filter_map(|line| line.split_once('\t')) {
        let (id, label) = (id.trim(), label.trim());
        let Some((id, label, effort)) = split_effort(id, label) else {
            models.push(Model { id: id.to_owned(), label: label.to_owned(), efforts: Vec::new() });
            continue;
        };
        // Only a model that has efforts can take one more. Another can share the ID by accident.
        if let Some(model) = models.iter_mut().find(|model| model.id == id && !model.efforts.is_empty()) {
            model.efforts.push(effort);
            model.efforts.sort_unstable();
            model.efforts.dedup();
        } else {
            models.push(Model { id: id.to_owned(), label: label.to_owned(), efforts: vec![effort] });
        }
    }
    Some(models).filter(|models| !models.is_empty())
}

/// Takes the effort off the end of an Antigravity ID and its label. `None` unless both name the
/// same effort, so that a model that only happens to end in such a word stays whole.
///
/// The lifetime `'a` says that both returned texts are parts of `id` and `label`, not copies.
fn split_effort<'a>(id: &'a str, label: &'a str) -> Option<(&'a str, &'a str, Effort)> {
    let (base, slug) = id.rsplit_once('-')?;
    let (name, level) = label.strip_suffix(')')?.rsplit_once(" (")?;
    let effort = Effort::from_slug(slug)?;
    level.eq_ignore_ascii_case(slug).then_some((base, name, effort))
}

/// The ID that Antigravity lists for `model` at `effort`.
#[must_use]
pub fn antigravity_id(model: &str, effort: Option<Effort>) -> String {
    match effort {
        Some(effort) => format!("{model}-{}", effort.slug()),
        None => model.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for reading the lists of models and for changing a choice.

    use super::*;

    /// Checks that hidden models and efforts that Rivet doesn't offer are left out.
    #[test]
    fn codex_lists_what_people_can_choose() {
        let output = r#"{"models": [
            {"slug": "gpt-a", "display_name": "GPT-A", "visibility": "list", "new_field": 1,
             "supported_reasoning_levels": [{"effort": "high", "description": "x"}, {"effort": "low"}, {"effort": "persistent"}]},
            {"slug": "gpt-b", "display_name": "GPT-B", "visibility": "hide", "supported_reasoning_levels": []}
        ]}"#;
        let expected = Model { id: "gpt-a".into(), label: "GPT-A".into(), efforts: vec![Effort::Low, Effort::High] };
        assert_eq!(read_codex(output), Some(vec![expected]));
        assert_eq!(read_codex(r#"{"models": []}"#), None);
        assert_eq!(read_codex("not json"), None);
    }

    /// Checks that the efforts of one Antigravity model are joined, that other models stay whole, and
    /// that each joined model leads back to an ID from the list.
    #[test]
    fn antigravity_lists_each_model_once() {
        let output = "Fetching available models...\n\
            neon-high\tNeon (High)\nneon-low\tNeon (Low)\nplanner\tPlanner (Carbon)\nsky-high\tSky High\n";
        let models = read_antigravity(output).unwrap();
        let expected = [
            Model { id: "neon".into(), label: "Neon".into(), efforts: vec![Effort::Low, Effort::High] },
            Model { id: "planner".into(), label: "Planner (Carbon)".into(), efforts: vec![] },
            Model { id: "sky-high".into(), label: "Sky High".into(), efforts: vec![] },
        ];
        assert_eq!(models, expected);
        assert_eq!(antigravity_id("neon", Some(Effort::High)), "neon-high");
        assert_eq!(antigravity_id("planner", None), "planner");
        assert_eq!(read_antigravity("Fetching available models...\n"), None);
    }

    /// Checks that an effort stays when the next model has it, and is never one that it lacks.
    #[test]
    fn a_new_model_gets_an_effort_that_it_accepts() {
        let model = |id: &str, efforts: &[Effort]| Model { id: id.into(), label: id.into(), efforts: efforts.to_vec() };
        let mut choice = Choice { model: Some("a".into()), effort: Some(Effort::High) };
        choice.pick(Some(&model("b", &[Effort::Low, Effort::High])));
        assert_eq!(choice, Choice { model: Some("b".into()), effort: Some(Effort::High) });
        choice.pick(Some(&model("c", &[Effort::Low, Effort::Medium])));
        assert_eq!(choice.effort, Some(Effort::Low));
        choice.pick(Some(&model("d", &[])));
        assert_eq!(choice, Choice { model: Some("d".into()), effort: None });
        choice.pick(None);
        assert_eq!(choice, Choice::default());
    }
}
