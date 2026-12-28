//! A picker snapshot is never authority to edit a new object at the old name.
//! Re-list on a fresh channel before a change. Never replay an edit on error.
use super::*;
use xb_protocol::{
    control::FEAT_FILE_MANAGE,
    exchange::{Entry, Revision},
};

pub struct Management {
    pub area: Area,
    pub moving: Option<Selected>,
    revisions: Vec<Revision>,
}

#[derive(Clone)]
pub struct Selected {
    pub area: Area,
    pub folder: Vec<String>,
    pub name: String,
    revision: Option<Revision>,
}

impl Selected {
    pub fn parse(inbox: bool, path: &str) -> Result<Self> {
        let (folder, name) = if let Some((parent, name)) = path.rsplit_once('/') {
            ensure!(parent != ".", "omit ./ in a relative path");
            (folder_components(parent)?, name)
        } else {
            (Vec::new(), path)
        };
        check_name(name)?;
        Ok(Self {
            area: if inbox { Area::Inbox } else { Area::Outbox },
            folder,
            name: name.into(),
            revision: None,
        })
    }
}

impl Directory {
    pub fn select(&self, index: usize) -> Option<Selected> {
        let m = self.management.as_ref()?;
        Some(Selected {
            area: m.area,
            folder: self.folder.clone(),
            name: self.entries.get(index)?.name.clone(),
            revision: Some(*m.revisions.get(index)?),
        })
    }
}

pub(super) async fn run(
    stream: &mut Stream<'_>,
    area: Area,
    folder: Vec<String>,
    moving: Option<Selected>,
    edit: Option<(Selected, Change)>,
) -> Result<Outcome> {
    use FileMessage::*;
    ensure!(
        stream.wire.negotiated().has(FEAT_FILE_MANAGE),
        "remote management requires an updated gateway and server"
    );
    stream.send(Manage(area, folder.clone())).await?;
    let mut entries: Vec<Entry> = vec![];
    let mut revisions = vec![];
    let complete = loop {
        let Inventory(page, end) = stream.receive().await? else {
            bail!("expected remote directory");
        };
        ensure!(
            (entries.is_empty() || !page.is_empty()) && entries.len() + page.len() <= MAX_LISTING,
            "invalid inventory size"
        );
        for (item, rev) in page {
            ensure!(
                entries.last().is_none_or(|e| e.name < item.name),
                "unordered inventory"
            );
            entries.push(item);
            revisions.push(rev);
        }
        if end != PageEnd::More {
            break end == PageEnd::Complete;
        }
        ensure!(entries.len() < MAX_LISTING, "inventory too large");
    };
    let outcome = if let Some((item, change)) = edit {
        let i = entries
            .binary_search_by(|e| e.name.cmp(&item.name))
            .map_err(|_| anyhow::anyhow!("item unavailable or remote listing changed"))?;
        let revision = revisions[i];
        ensure!(
            item.revision.is_none_or(|r| r == revision),
            "remote listing changed"
        );
        stream.send(Edit(item.name, revision, change)).await?;
        Outcome::Edited(area, folder)
    } else {
        stream.send(End(0)).await?;
        Outcome::Directory(Directory {
            folder,
            entries,
            complete,
            management: Some(Management {
                area,
                moving,
                revisions,
            }),
        })
    };
    ensure!(
        stream.receive().await? == Stored(0),
        "missing management receipt, refresh to verify"
    );
    Ok(outcome)
}
