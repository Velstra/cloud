//! Asked by name before something is opened that only one node may have open.
//!
//! A pass works from lists, and a list may be some seconds old. For most of what a pass
//! does that costs another pass. A guest that is started, or a volume that is opened,
//! may be another node's by now, so the object itself is read first. Once it says that
//! this node holds it, only this node lets go of it, or a fencing.
//!
//! What cannot be read is not opened.

use velstra_cloud_model::resources::{Attachment, Instance};

use super::{Agent, Ownership};

impl Agent {
    /// Whether this node still holds a guest it is about to start.
    pub(super) async fn still_holds(&self, instance: &Instance) -> Result<(), String> {
        let name = instance.meta.name.to_string();
        let now = self.cell.instance(&name).await.map_err(|e| {
            format!("{name} is not started: could not ask whether this node still holds it: {e}")
        })?;
        let is_held = now.is_some_and(|now| {
            now.status.node.as_deref() == Some(&self.config.node) && !self.was_fenced_from(&now)
        });
        if is_held {
            return Ok(());
        }
        tracing::warn!(instance = %name,
            "not started: it is in this node's list, and the cell says that this node does not \
             hold it any more");
        Err(format!(
            "{name} is not started: this node does not hold it any more"
        ))
    }

    /// Whether a volume is still to be opened here, for the guest of this attachment.
    pub(super) async fn is_still_attached(&self, listed: &Attachment) -> Result<(), String> {
        let volume = &listed.spec.volume;
        let now = self.attachment_now(listed).await?;
        let is_mine = self.ownership(holder_of(&now), Some(&now.spec.node)) == Ownership::Mine;
        if !is_mine || now.spec != listed.spec {
            return Err(self.not_opened(listed));
        }
        let guest = self
            .cell
            .instance(&listed.spec.instance)
            .await
            .map_err(|e| {
                format!("{volume} is not opened: could not ask where its guest is: {e}")
            })?;
        // One that has not arrived yet is nobody else's.
        let is_elsewhere = guest.is_some_and(|guest| {
            let (holder, assigned) = (guest.status.node.as_deref(), guest.spec.node.as_deref());
            self.ownership(holder, assigned) == Ownership::Skip || self.was_fenced_from(&guest)
        });
        match is_elsewhere {
            true => Err(self.not_opened(listed)),
            false => Ok(()),
        }
    }

    /// The attachment as it is now, if it is still the one that was listed.
    pub(super) async fn attachment_now(&self, listed: &Attachment) -> Result<Attachment, String> {
        let (name, volume) = (listed.meta.name.to_string(), &listed.spec.volume);
        let now = self.cell.attachment(&name).await.map_err(|e| {
            format!("{volume} is not opened: could not ask whether it is still attached: {e}")
        })?;
        now.filter(|now| {
            now.meta.uid == listed.meta.uid
                && !now.meta.is_deleting()
                && now.spec.volume == listed.spec.volume
                && now.spec.instance == listed.spec.instance
        })
        .ok_or_else(|| self.not_opened(listed))
    }

    fn not_opened(&self, listed: &Attachment) -> String {
        let (name, volume) = (&listed.meta.name, &listed.spec.volume);
        tracing::warn!(attachment = %name, %volume,
            "not opened: the attachment is in this node's list, and the cell says that it is \
             another one by now");
        format!("{volume} is not opened: {name} is not what it was when it was listed")
    }
}

/// The node an attachment is open on, as far as it was reported. The entry of a node it
/// was recovered from does not count any more.
pub(super) fn holder_of(attachment: &Attachment) -> Option<&str> {
    let labels = &attachment.meta.labels;
    let assigned = Some(attachment.spec.node.as_str());
    let holder = attachment.status.node.as_deref();
    holder.filter(|holder| !velstra_cloud_model::ha::taken_from(labels, assigned, holder))
}
