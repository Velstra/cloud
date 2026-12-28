//! Where the bytes of an image may come from, as far as its URL says.
//!
//! The rule is that of the machines that fetch it, and is theirs to apply: only they
//! see which address a name has. This says early what no machine would fetch.

use std::sync::Arc;

use serde_json::Value;
use velstra_cloud_fetch::{Fetcher, InternalServer, Why};
use velstra_cloud_model::{
    meta::ResourceName,
    resources::{Image, ImageSpec},
};

use super::{Api, told};
use crate::{
    auth::Identity,
    collection::Patch,
    error::{ApiError, ApiResult},
};

impl Api {
    /// The servers images may come from without being at a public address.
    pub fn with_image_servers(mut self, servers: Vec<InternalServer>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("image servers are named before the API is shared");
        inner.image_servers = servers;
        self
    }

    /// Refuse a source that no machine of this cell would fetch from. `before` is what
    /// the image has now, so that sending the whole object back changes nothing.
    ///
    /// A `file://` source is another rule's.
    pub(super) fn refuse_a_source_nobody_fetches(
        &self,
        sent: Option<&Value>,
        before: Option<&ImageSpec>,
    ) -> ApiResult<()> {
        let source = sent.and_then(|spec| spec.get("source_url"));
        let source = source.and_then(Value::as_str).unwrap_or_default();
        let is_as_before = before.is_some_and(|image| image.source_url == source);
        if source.is_empty() || is_as_before || super::is_local_source(source) {
            return Ok(());
        }
        let inner = &self.inner;
        let fetcher = Fetcher::new(inner.image_servers.clone());
        let judged = fetcher
            .reserving(inner.reserved_networks.clone())
            .may_name(source);
        let Err(failed) = judged else { return Ok(()) };
        let why = match failed.why {
            Why::NotAUrl => failed.why.to_string(),
            _ => "images are not fetched from this address. The source has to be on a server \
                  with a public one, or on a server that the operator of this cell allows"
                .to_string(),
        };
        Err(ApiError::invalid(why).at("spec.source_url"))
    }

    /// A project that sends an image back as it read it says nothing about a source it
    /// was told without its directory. See [`told::local_source`].
    pub(super) async fn leave_a_source_as_told(
        &self,
        name: &ResourceName,
        patch: &mut Patch,
        who: &Identity,
    ) -> ApiResult<()> {
        let spec = patch.spec.as_mut().and_then(Value::as_object_mut);
        let Some(spec) = spec.filter(|_| !self.may_see_machines(who)) else {
            return Ok(());
        };
        let Some(sent) = spec.get("source_url").and_then(Value::as_str) else {
            return Ok(());
        };
        if !super::is_local_source(sent) {
            return Ok(());
        }
        let stored: Image = self.typed(name).await?;
        if told::local_source(&stored.spec.source_url).as_deref() == Some(sent) {
            spec.remove("source_url");
        }
        Ok(())
    }
}
