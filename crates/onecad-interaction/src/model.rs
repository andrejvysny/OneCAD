use crate::{parameter_set::DragOrigin, NumericParameter, ParameterKey, ParameterSet, Readiness};
use onecad_core::{
    document::{
        record::{Operation, OperationRecord},
        refs::SketchRegionRef,
        variables::Scalar,
    },
    edit::EditCommand,
    ids::{BodyId, RecordId, SketchId, SnapshotId},
};
use onecad_scene::{CaptureIdentity, SceneIdentity};
use std::{collections::BTreeMap, sync::Arc};

pub use onecad_app::dto::{EvaluatedExpressionDto, PreviewResultDto, RegenFinished};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentContext {
    pub document_id: String,
    pub runtime_session: String,
    pub revision: u64,
    pub snapshot_id: SnapshotId,
    pub scene: SceneIdentity,
}

impl DocumentContext {
    pub fn same_runtime(&self, other: &Self) -> bool {
        self.document_id == other.document_id && self.runtime_session == other.runtime_session
    }
}

/// The operation that produced each body of one captured projection (its `created_by`).
/// Every body of that projection is listed: one that is missing no longer exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyProducers {
    pub scene: SceneIdentity,
    pub producers: BTreeMap<BodyId, RecordId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProfileSelection {
    pub profile: SketchRegionRef,
    pub context: DocumentContext,
    pub capture: CaptureIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestTag {
    pub context: DocumentContext,
    pub record_id: RecordId,
    pub gesture: u64,
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DraftStatus {
    Pending,
    Valid(Scalar),
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewStatus {
    Empty,
    /// The backend cannot preview this existing edit; Apply can still regenerate it.
    UnavailableForEdit,
    /// The edited feature succeeded, but another feature could not regenerate.
    EditWarning(String),
    /// This input repaired successfully; a later feature remains halted.
    RepairWarning(String),
    Pending,
    Ready,
    NeedsRepair,
    Failed(String),
    /// The kernel refused the edited feature. `message` is the fallback text; the
    /// host presents a named reason from `diagnostics` when it has one.
    Refused {
        message: String,
        diagnostics: Vec<onecad_core::regen::Diagnostic>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Editing,
    Committing,
    Accepted,
    Completed,
}

#[derive(Clone, Debug)]
pub struct ModelSession {
    pub tag: RequestTag,
    /// Base operation: choices and placement live here; Valid fields override its slots.
    pub record: OperationRecord,
    pub editing_existing: bool,
    pub repair: Option<onecad_app::api::InputRepair>,
    pub params: ParameterSet,
    /// Projection of the focused field, written only by the reducer. Undefined
    /// (`""`/Pending) without focus; gate on `params.readiness()`.
    pub draft: String,
    pub draft_status: DraftStatus,
    pub preview: PreviewStatus,
    pub phase: SessionPhase,
    /// Operation at begin; an unchanged existing edit closes without a command.
    pub(crate) origin: Box<Operation>,
    pub(crate) drag: Option<Box<DragOrigin>>,
    pub(crate) progress: crate::preview_progress::PreviewProgress,
    /// "Copy" placement: Confirm commits an inert `DetachComponent` twin instead
    /// of the linked `PlaceComponent`. Session state, never part of the record.
    pub(crate) copy: bool,
    /// The worker's mate-resolved placement from the preview of the CURRENT
    /// draft (SCHEMA §7.6 `matePlacement`); cleared on every draft change.
    pub(crate) mate_placement: Option<onecad_core::document::record::FrozenPlacement>,
}

impl ModelSession {
    /// Focused scalar parameter.
    pub fn parameter(&self) -> Option<NumericParameter> {
        self.params.focus().map(ParameterKey::parameter)
    }
    /// Evaluated value of `key`; None while pending or invalid.
    pub fn value(&self, key: impl Into<ParameterKey>) -> Option<f64> {
        self.params.value(key.into())
    }
    /// Base with the evaluated field overrides, as placement handles see it.
    pub fn effective_op(&self) -> Operation {
        self.params.overlay(&self.record.op)
    }
    /// Whether Confirm will commit a detached copy rather than a linked instance.
    pub fn copies_component(&self) -> bool {
        self.copy
    }
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
    pub fn ready(&self) -> bool {
        self.phase == SessionPhase::Editing
            && self.progress.validated.as_ref() == Some(&self.tag)
            && self.params.readiness() == Readiness::Ready
            && (self.preview == PreviewStatus::Ready
                || self.repair.is_some() && matches!(self.preview, PreviewStatus::RepairWarning(_))
                || self.repair.is_none()
                    && self.editing_existing
                    && matches!(self.preview, PreviewStatus::EditWarning(_))
                || self.repair.is_none()
                    && self.editing_existing
                    && self.preview == PreviewStatus::UnavailableForEdit)
    }
    /// Display-only completions retain their own revision while a newer draft waits.
    pub fn displays_preview(&self, tag: &RequestTag) -> bool {
        self.progress.displayed.as_ref() == Some(tag)
            && self.tag.context == tag.context
            && self.tag.gesture == tag.gesture
            && self.tag.record_id == tag.record_id
    }

    /// Desired, submitted, displayed and validated revisions; zero means absent.
    pub fn preview_revisions(&self) -> [u64; 4] {
        let revision = |tag: &Option<RequestTag>| tag.as_ref().map_or(0, |tag| tag.sequence);
        [
            self.tag.sequence,
            revision(&self.progress.submitted),
            revision(&self.progress.displayed),
            revision(&self.progress.validated),
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeatureOutcome {
    Published,
    Noop,
    NeedsRepair,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug)]
pub enum CommitStatus {
    Idle,
    Pending(RequestTag),
    Rejected(String),
    Accepted {
        tag: RequestTag,
        revision: u64,
        rollback_token: Option<String>,
    },
    /// Authoring succeeded, but no authoritative regeneration result arrived.
    CompletionUnavailable {
        tag: RequestTag,
        accepted_revision: u64,
        rollback_token: Option<String>,
        message: String,
    },
    Completed {
        tag: RequestTag,
        accepted_revision: u64,
        rollback_token: Option<String>,
        outcome: FeatureOutcome,
        completion: Box<RegenFinished>,
    },
}

#[derive(Debug)]
pub enum Action {
    BeginInputRepair {
        repair: Box<onecad_app::api::InputRepair>,
        gesture: u64,
        context: DocumentContext,
    },
    BeginOperationEdit {
        record: Box<OperationRecord>,
        gesture: u64,
        context: DocumentContext,
    },
    ContextChanged(Option<DocumentContext>),
    /// Body ownership of the accepted context's projection; another scene's is ignored.
    BodyProducersChanged(Arc<BodyProducers>),
    SelectProfile(Box<ProfileSelection>),
    /// Deselect authoring inputs without changing a tool or the document.
    ClearSelection,
    BeginExtrude {
        record_id: RecordId,
        gesture: u64,
        step_index: u32,
    },
    /// The host supplies a fresh record identity and complete promoted inputs.
    BeginOperation {
        record: Box<OperationRecord>,
        fields: Vec<ParameterKey>,
        focus: Option<ParameterKey>,
        gesture: u64,
        context: DocumentContext,
    },
    BeginEdit {
        record: Box<OperationRecord>,
        gesture: u64,
        context: DocumentContext,
    },
    BeginParameterEdit {
        record: Box<OperationRecord>,
        parameter: NumericParameter,
        gesture: u64,
        context: DocumentContext,
    },
    /// Typed text for the focused field.
    DraftChanged(String),
    /// Typed text for one declared field; an open drag is committed first.
    ParameterChanged {
        key: ParameterKey,
        text: String,
    },
    /// Moves the projected draft only; nothing is re-evaluated.
    FocusParameter(ParameterKey),
    ParameterDrag(DragPhase),
    ModelingOptionsChanged {
        tag: RequestTag,
        options: crate::ModelingOptions,
    },
    ExtrudeModeChanged(onecad_core::document::record::BooleanMode),
    /// Host admits only visible, healthy bodies from this accepted document context.
    ExtrudeTargetChanged {
        body: Option<onecad_core::ids::BodyId>,
        context: DocumentContext,
    },
    FlipExtrude,
    TransformDraftChanged {
        translate: [f64; 3],
        axis: [f64; 3],
        angle_degrees: f64,
    },
    Evaluated {
        tag: RequestTag,
        result: Result<EvaluatedExpressionDto, String>,
    },
    PreviewFinished {
        tag: RequestTag,
        result: Result<PreviewResultDto, String>,
    },
    EditPreviewFinished {
        tag: RequestTag,
        result: Result<onecad_app::api::EditPreview, onecad_app::error::ApiError>,
    },
    Confirm,
    Cancel,
    /// The host dropped the tool's in-flight evaluation and preview (its document
    /// tab was parked); re-issue the unchanged draft under a fresh sequence.
    Republish,
    CommitAccepted {
        tag: RequestTag,
        revision: u64,
        rollback_token: Option<String>,
    },
    CommitRejected {
        tag: RequestTag,
        message: String,
    },
    CompletionUnavailable {
        tag: RequestTag,
        message: String,
    },
    RegenFinished {
        tag: RequestTag,
        completion: Box<RegenFinished>,
    },
}

/// Pointer drags author drafts under a reducer-owned snapshot; only Confirm authors history.
#[derive(Debug)]
pub enum DragPhase {
    /// Snapshot the session; an already open drag is committed first.
    Begin,
    /// Drag-sourced text; never commits the open drag.
    Update {
        key: ParameterKey,
        text: String,
    },
    /// A handle's finite value in canonical mm/deg units, through the shared validator.
    Value {
        key: ParameterKey,
        text: String,
        value: onecad_core::expr::Value,
    },
    Commit,
    /// Restore the snapshot exactly, expressions included.
    Cancel,
}

#[derive(Debug)]
pub enum Effect {
    PreviewInputRepair {
        tag: RequestTag,
        repair: Box<onecad_app::api::InputRepair>,
    },
    ApplyInputRepair {
        tag: RequestTag,
        repair: Box<onecad_app::api::InputRepair>,
    },
    EvaluateExpression {
        tag: RequestTag,
        expression: String,
        site: &'static str,
    },
    Preview {
        tag: RequestTag,
        operation: Box<onecad_core::document::record::Operation>,
        sketch_id: Option<SketchId>,
        expected_snapshot: SnapshotId,
    },
    PreviewExistingEdit {
        tag: RequestTag,
        operation: Box<Operation>,
    },
    PublishPreview {
        tag: RequestTag,
        result: Box<PreviewResultDto>,
    },
    ClearPreview {
        gesture: u64,
    },
    /// The desired scalar changed; retain geometry identified by its displayed revision.
    InvalidatePreview,
    ApplyOperation {
        tag: RequestTag,
        command: Box<EditCommand>,
        hide_sketch: Option<SketchId>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoRoute {
    Text,
    Sketch,
    Model,
}

pub fn undo_route(text_focused: bool, sketch_session: bool) -> UndoRoute {
    if text_focused {
        UndoRoute::Text
    } else if sketch_session {
        UndoRoute::Sketch
    } else {
        UndoRoute::Model
    }
}

#[derive(Debug)]
pub struct Interaction {
    pub context: Option<DocumentContext>,
    pub selection: Option<ProfileSelection>,
    pub tool: Option<ModelSession>,
    pub status: CommitStatus,
    pub(crate) producers: Option<Arc<BodyProducers>>,
    pub(crate) sequence: u64,
    pub(crate) deferred_completion: Option<(RequestTag, Box<RegenFinished>)>,
}

impl Default for Interaction {
    fn default() -> Self {
        Self {
            context: None,
            selection: None,
            tool: None,
            status: CommitStatus::Idle,
            producers: None,
            sequence: 0,
            deferred_completion: None,
        }
    }
}
