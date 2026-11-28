//! `detectMarkers`: asking for an item's intros or credits to be found again.
//!
//! Detection runs by itself on what scans add, while the library's `markers.*.enabled` setting
//! (its own, else the server's) allows it; this is how a library's editors ask for an item they
//! know, as the reference's `PUT …/intro` and `…/credits` do.

use async_graphql::{Context, Enum, InputObject, Result, SimpleObject, ID};
use klapz_core::detection::{self, DetectionKind};
use klapz_core::RatingKey;

use crate::item::ITEM_TYPE;
use crate::marker::MarkerKindType;
use crate::node::GlobalId;
use crate::schema::ApiContext;

/// Why `detectMarkers` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum DetectMarkersErrorCode {
    /// No item whose library the caller edits has this id.
    ItemNotFound,
    /// Nothing finds this kind on this item: intros are a series', and only intros and credits
    /// are found.
    NotDetected,
    /// The server's or the library's `markers.*.enabled` setting is off.
    DetectionDisabled,
}

/// A request `detectMarkers` refused, and where in the input the reason lies.
#[derive(Debug, Clone, SimpleObject)]
pub struct DetectMarkersUserError {
    /// The path to the input field at fault.
    pub field: Vec<String>,
    /// What went wrong, for a person to read.
    pub message: String,
    /// What went wrong, for a program to branch on.
    pub code: DetectMarkersErrorCode,
}

impl DetectMarkersUserError {
    fn new(field: &str, code: DetectMarkersErrorCode) -> Self {
        let message = match code {
            DetectMarkersErrorCode::ItemNotFound => "no such item",
            DetectMarkersErrorCode::NotDetected => "this kind of marker is not detected here",
            DetectMarkersErrorCode::DetectionDisabled => {
                "detection of this kind of marker is turned off for this library"
            }
        };
        Self {
            field: vec!["input".to_owned(), field.to_owned()],
            message: message.to_owned(),
            code,
        }
    }
}

/// An item to look at again.
#[derive(Debug, InputObject)]
pub struct DetectMarkersInput {
    /// Echoed back in the payload, for the client to match the two.
    pub client_mutation_id: Option<String>,
    /// A film, an episode, a season or a series, as returned in its `id`; a season's or a
    /// series' episodes are looked at, an episode with the rest of its season, which its
    /// intro is found by. The caller must be an admin of its library or an owner.
    pub item_id: ID,
    /// `INTRO`, `CREDITS` or both; both when absent. Intros are found on series only.
    pub kinds: Option<Vec<MarkerKindType>>,
    /// Whether what detection or an import found is looked for again and replaced, rather
    /// than only what failed. A marker set by hand is never replaced.
    #[graphql(default = false)]
    pub force: bool,
}

/// What `detectMarkers` did.
#[derive(Debug, SimpleObject)]
pub struct DetectMarkersPayload {
    /// As given in the input.
    pub client_mutation_id: Option<String>,
    /// Whether detection was asked to look: false when refused, or when the item holds no
    /// film or episode. It runs in the background; the item's `markers` change once it is
    /// done.
    pub queued: bool,
    /// Why the request was refused. Empty on success.
    pub user_errors: Vec<DetectMarkersUserError>,
}

pub(crate) async fn detect(
    context: &Context<'_>,
    input: DetectMarkersInput,
) -> Result<DetectMarkersPayload> {
    let (queued, user_errors) = match request(context, &input).await? {
        Ok(queued) => (queued, Vec::new()),
        Err(error) => (false, vec![error]),
    };
    Ok(DetectMarkersPayload {
        client_mutation_id: input.client_mutation_id,
        queued,
        user_errors,
    })
}

async fn request(
    context: &Context<'_>,
    input: &DetectMarkersInput,
) -> Result<std::result::Result<bool, DetectMarkersUserError>> {
    let not_found = Err(DetectMarkersUserError::new(
        "itemId",
        DetectMarkersErrorCode::ItemNotFound,
    ));
    let Some(id) = GlobalId::decode(&input.item_id)
        .ok()
        .filter(|decoded| decoded.type_name == ITEM_TYPE)
    else {
        return Ok(not_found);
    };
    let Some(item) = crate::schema::readable_item(context, RatingKey::new(id.key)).await? else {
        return Ok(not_found);
    };
    if !crate::access::can_edit(context, item.section_id) {
        return Ok(not_found);
    }
    let asked = input
        .kinds
        .clone()
        .unwrap_or_else(|| vec![MarkerKindType::Intro, MarkerKindType::Credits]);
    let api = context.data::<ApiContext>()?;
    let library = api.library.section(item.section_id).await?;
    let mut kinds = Vec::with_capacity(asked.len());
    for kind in asked {
        let kind = match kind {
            MarkerKindType::Intro => DetectionKind::Intros,
            MarkerKindType::Credits => DetectionKind::Credits,
            MarkerKindType::Commercial | MarkerKindType::Bookmark => {
                return Ok(Err(DetectMarkersUserError::new(
                    "kinds",
                    DetectMarkersErrorCode::NotDetected,
                )))
            }
        };
        if !kind.applies_to(library.kind) {
            return Ok(Err(DetectMarkersUserError::new(
                "kinds",
                DetectMarkersErrorCode::NotDetected,
            )));
        }
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    for kind in &kinds {
        if !detection::is_enabled(api.settings.as_ref(), library.id, library.kind, *kind).await? {
            return Ok(Err(DetectMarkersUserError::new(
                "kinds",
                DetectMarkersErrorCode::DetectionDisabled,
            )));
        }
    }
    Ok(Ok(api
        .scans
        .detect_markers(library.id, item.id, &kinds, input.force)
        .await?))
}
