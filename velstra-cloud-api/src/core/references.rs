//! Whether what a spec names may be named there, asked where one is written.
//!
//! The rule is [`velstra_cloud_model::references`]. What it cannot say from the
//! names alone is looked up here: whether an image is shared with the project,
//! and whether the cell offers a network to its projects.

use serde_json::{Value, json};
use velstra_cloud_model::{
    Condition, ConditionStatus,
    meta::{ResourceName, set_condition},
    references::{
        NOT_OF_THIS_PROJECT, REFERENCES_CONDITION, Stranger, Whose, images_elsewhere, of, stranger,
    },
    resources::{Network, SHARED_WITH_EVERY_PROJECT, Subnet, shared_with_project},
};

use super::Api;
use crate::error::{ApiError, ApiResult, Code};

fn refused(stranger: &Stranger) -> ApiError {
    let field = crate::json::to_camel(&stranger.field.replace('/', "."));
    ApiError::invalid(stranger.to_string()).at(format!("spec.{field}"))
}

/// Say on an object that names a stranger why nobody acts on it.
///
/// Computed on the way out like the other judgements: some of these objects have
/// a machine that writes their status, and nobody else may.
pub(super) fn answer(document: &mut Value) {
    let name = super::joined(&document["meta"]["name"]);
    let Some(object) = name.and_then(|name| ResourceName::parse(&name).ok()) else {
        return;
    };
    let Some(stranger) = document.get("spec").and_then(|s| stranger(&object, s)) else {
        return;
    };
    let mut conditions: Vec<Condition> =
        serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
    let why = format!("{stranger}, so nothing is done with this object as long as it names it");
    let generation = document["meta"]["generation"].as_u64().unwrap_or(0);
    set_condition(
        &mut conditions,
        Condition::new(
            REFERENCES_CONDITION,
            ConditionStatus::False,
            NOT_OF_THIS_PROJECT,
            &why,
            generation,
        ),
    );
    document["status"]["conditions"] = json!(conditions);
}

impl Api {
    /// `spec` is a whole one or what a change carries. The same for everybody:
    /// what is stored is asked about again by those who act on it, and they do
    /// not know who wrote it.
    pub(super) async fn refuse_a_stranger(
        &self,
        object: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        if let Some(stranger) = stranger(object, spec) {
            return Err(refused(&stranger));
        }
        for image in images_elsewhere(object, spec) {
            if !self.is_shared(&image, object).await? {
                return Err(refused(&image));
            }
        }
        self.refuse_what_the_cell_does_not_offer(object, spec).await
    }

    async fn is_shared(&self, image: &Stranger, object: &ResourceName) -> ApiResult<bool> {
        let stored = self.collection("images")?.get(&image.name).await?;
        let shared_with: Vec<String> = stored
            .and_then(|image| serde_json::from_value(image["spec"]["shared_with"].clone()).ok())
            .unwrap_or_default();
        Ok(match object.project() {
            Some(project) => shared_with_project(&shared_with, project),
            // Only an operator writes in the cell. One publishes any image; a
            // name that is left to be read by everybody has to be for everybody.
            None => {
                image.field == "from"
                    || shared_with
                        .iter()
                        .any(|with| with == SHARED_WITH_EVERY_PROJECT)
            }
        })
    }

    /// Of the cell's networks a project may use those that are external: they
    /// are its public address pools.
    async fn refuse_what_the_cell_does_not_offer(
        &self,
        object: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        if object.project().is_none() {
            return Ok(());
        }
        let offered: Vec<_> = of(object.collection())
            .filter(|reference| reference.whose == Whose::BesideOrTheCells)
            .flat_map(|reference| {
                reference
                    .named(spec)
                    .into_iter()
                    .map(move |n| (reference, n))
            })
            .collect();
        for (reference, name) in offered {
            let parsed = ResourceName::parse(name)?;
            if parsed.project().is_some() || self.is_offered(&parsed).await? {
                continue;
            }
            let why = format!("`{name}` is not on an external network, so no project can use it");
            let field = crate::json::to_camel(reference.field);
            return Err(ApiError::invalid(why).at(format!("spec.{field}")));
        }
        Ok(())
    }

    /// What is not there is said to be missing by whoever looks for it.
    async fn is_offered(&self, name: &ResourceName) -> ApiResult<bool> {
        let network = match name.collection() {
            "networks" => name.clone(),
            "subnets" => match self.typed(name).await {
                Ok(Subnet { spec, .. }) => ResourceName::parse(&spec.network)?,
                Err(error) if error.code == Code::NotFound => return Ok(true),
                Err(error) => return Err(error),
            },
            _ => return Ok(true),
        };
        match self.typed(&network).await {
            Ok(Network { spec, .. }) => Ok(spec.external),
            Err(error) if error.code == Code::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }
}
