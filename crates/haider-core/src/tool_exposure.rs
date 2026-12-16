//! Session tool discovery changes presentation, never the authorized catalog.

use super::*;
use std::any::Any;
use std::collections::BTreeSet;

/// Opaque immutable admission state owned by the catalog implementation.
/// The core retains it alongside the matching definitions, never edits it.
pub trait ToolCatalogSnapshot: Any + Send + Sync + std::fmt::Debug {
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

/// Nested tool schemas and admission share the authorized, exposed names.
/// Projection is pure so fallback preparation cannot publish active admission.
pub trait ToolCatalogProjection: Send + Sync + std::fmt::Debug {
    fn project(
        &self,
        authorized: &[ToolDefinition],
        exposed: &[ToolDefinition],
    ) -> Arc<[ToolDefinition]>;

    fn activate(&self, exposed: &[ToolDefinition]);

    /// Install already-prepared admission state without constructing a catalog.
    fn install(&self, snapshot: &Arc<dyn ToolCatalogSnapshot>, authorized: Arc<[ToolDefinition]>);
}

/// One immutable starting presentation of a scoped tool pack. The full
/// authorization snapshots remain available for discovery and provider changes.
#[derive(Debug, Clone)]
pub struct PreparedToolCatalog {
    exposure: Option<ToolExposure>,
    current: Arc<[ToolDefinition]>,
    digest: String,
    fallback: Option<(Arc<[ToolDefinition]>, String)>,
    snapshot: Arc<dyn ToolCatalogSnapshot>,
}

impl PreparedToolCatalog {
    /// Packs already contain the scoped nested schemas. Select the starting
    /// presentation directly; neither full-catalog activation nor reprojection
    /// is needed before enabling discovery.
    pub fn new(
        packs: &SharedToolPacks,
        discovery: Option<(ToolCapabilityProfile, Vec<String>)>,
        snapshot: Arc<dyn ToolCatalogSnapshot>,
    ) -> Self {
        let exposure = discovery.map(|(profile, promoted)| ToolExposure {
            profile,
            promoted: promoted.into_iter().collect(),
            current: Arc::clone(&packs.current),
            fallback: packs.fallback.as_ref().map(|(tools, _)| Arc::clone(tools)),
        });
        let current = exposure.as_ref().map_or_else(
            || Arc::clone(&packs.current),
            |exposure| exposure.select(&packs.current),
        );
        let digest = exposure.as_ref().map_or_else(
            || packs.current_digest.clone(),
            |_| canonical_tool_definitions_digest(&current),
        );
        let fallback = packs.fallback.as_ref().map(|(tools, digest)| {
            exposure.as_ref().map_or_else(
                || (Arc::clone(tools), digest.clone()),
                |exposure| {
                    let tools = exposure.select(tools);
                    let digest = canonical_tool_definitions_digest(&tools);
                    (tools, digest)
                },
            )
        });
        Self {
            exposure,
            current,
            digest,
            fallback,
            snapshot,
        }
    }
}

impl HarnessConfig {
    /// Install cached definitions, discovery ceiling, digest, compactor view and
    /// admission snapshot together. Cache-hit turn setup only clones handles.
    pub fn install_prepared_tool_catalog(
        &mut self,
        packs: SharedToolPacks,
        state: &ProviderDerivedRequestState,
        catalog: &PreparedToolCatalog,
    ) {
        self.install_shared_tool_packs_unprojected(packs, state);
        self.tool_exposure = catalog.exposure.clone();
        self.enforce_advertised_tool_ceiling |= catalog.exposure.is_some();
        self.shared_tools = Some(Arc::clone(&catalog.current));
        self.tool_pack_digest = Some(catalog.digest.clone());
        let (fallback, digest) = catalog.fallback.clone().unzip();
        self.shared_provider_tool_fallback_tools = fallback;
        self.provider_tool_fallback_digest = digest;
        if let Some(projection) = &self.tool_catalog_projection {
            let authorized = catalog.exposure.as_ref().map_or_else(
                || Arc::clone(&catalog.current),
                |exposure| Arc::clone(&exposure.current),
            );
            projection.install(&catalog.snapshot, authorized);
        }
        if let Some(compactor) = &self.context_compactor
            && let Some(updated) = compactor.with_tool_definitions(Arc::clone(&catalog.current))
        {
            self.context_compactor = Some(updated);
        }
        if let Some(boundaries) = &mut self.usage_scope.cache_boundaries {
            boundaries.tool_pack = catalog.digest.clone();
        }
    }
}

const CODING_TOOLS: &[&str] = &[
    "fs_read",
    "fs_glob",
    "fs_search",
    "fs_edit",
    "fs_write",
    "process_exec",
    // `test_run` (AX-1 wishlist #4) is deliberately NOT in the initial pack:
    // the default instruct-pipe byte ratchet (permissions_core_tests) has
    // zero headroom, so the affordance stays one `list_tools` promotion away
    // until the owner re-baselines that budget.
    // Delegation must be callable on the first request, including by
    // headless clients. This remains an intersection with the granted pack.
    "spawn_subagent",
    "todo_write",
    "task_outcome",
    "list_tools",
];
const HEADLESS_CODING_TOOLS: &[&str] = &[
    "fs_read",
    "fs_glob",
    "fs_search",
    "fs_edit",
    "fs_write",
    "process_exec",
    "spawn_subagent",
    "list_tools",
];
/// Initial schema presentation, intersected with the installed authorized
/// catalog. Profiles do not grant permissions or remove discoverable tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolCapabilityProfile {
    /// General coding, including first-request delegation and task tracking.
    #[default]
    Coding,
    /// Headless coding keeps delegation; task tracking is one discovery away.
    HeadlessCoding,
    /// Locate and inspect files; mutations remain available through discovery.
    Inspection,
    /// Filesystem/process workflows without task-tracking or delegation schemas.
    Automation,
    /// Start with the discovery entry point alone.
    Discovery,
}

impl ToolCapabilityProfile {
    /// Stable configuration names; unknown values must not select a new pack.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "coding" => Some(Self::Coding),
            "headless" => Some(Self::HeadlessCoding),
            "inspection" => Some(Self::Inspection),
            "automation" => Some(Self::Automation),
            "discovery" => Some(Self::Discovery),
            _ => None,
        }
    }

    /// Stable names in the profile's first advertised request. Downstream
    /// capability projections (including orchestration child catalogs) must
    /// use this same list so presentation and execution ceilings cannot
    /// disagree.
    pub fn initial_tools(self) -> &'static [&'static str] {
        match self {
            Self::Coding => CODING_TOOLS,
            Self::HeadlessCoding => HEADLESS_CODING_TOOLS,
            Self::Inspection => &["list_tools", "fs_read", "fs_glob", "fs_search"],
            Self::Automation => &[
                "list_tools",
                "fs_read",
                "fs_glob",
                "fs_search",
                "fs_write",
                "fs_edit",
                "process_exec",
            ],
            Self::Discovery => &["list_tools"],
        }
    }
}

const DISCOVERY_ROW_CAP: usize = 8;

/// First-request delegation needs only the ordinary task/prompt contract.
/// Keep the authorized full definition in the exposure snapshot so discovery
/// can describe and promote every optional control without losing its schema.
/// Unfamiliar schemas keep their full definition rather than inventing fields
/// or dropping constraints that might refer to an optional property.
fn default_delegation_definition(tool: &ToolDefinition) -> Option<ToolDefinition> {
    if tool.name != "spawn_subagent" {
        return None;
    }
    let schema = tool.input_schema.as_object()?;
    if schema.get("type")?.as_str() != Some("object")
        || schema.keys().any(|key| {
            !matches!(
                key.as_str(),
                "type" | "properties" | "required" | "additionalProperties"
            )
        })
    {
        return None;
    }
    let required = schema.get("required")?.as_array()?;
    if required.len() != 2
        || !["task", "prompt"]
            .iter()
            .all(|name| required.iter().any(|value| value.as_str() == Some(*name)))
    {
        return None;
    }
    let properties = schema.get("properties")?.as_object()?;
    let task = properties.get("task")?;
    let prompt = properties.get("prompt")?;
    if task.get("type")?.as_str() != Some("string")
        || prompt.get("type")?.as_str() != Some("string")
    {
        return None;
    }
    let mut definition = tool.clone();
    definition.description = HarnessConfig::SPAWN_SUBAGENT_DESCRIPTION.into();
    let mut initial_properties = serde_json::json!({
        "task": task,
        "prompt": prompt,
    });
    if let Some(background) = properties.get("background") {
        initial_properties["background"] = background.clone();
    }
    if let Some(wait_ms) = properties.get("wait_ms") {
        initial_properties["wait_ms"] = wait_ms.clone();
    }
    definition.input_schema["properties"] = initial_properties;
    Some(definition)
}

#[derive(Debug, Clone)]
pub(super) struct ToolExposure {
    profile: ToolCapabilityProfile,
    promoted: BTreeSet<String>,
    current: Arc<[ToolDefinition]>,
    fallback: Option<Arc<[ToolDefinition]>>,
}

impl ToolExposure {
    // Filter in catalog order. Discovery order, duplicate calls and set
    // iteration can never reorder a stable advertised prefix.
    fn select(&self, full: &[ToolDefinition]) -> Arc<[ToolDefinition]> {
        // A restricted catalog without discovery must remain reachable.
        // This also preserves explicit child/lockdown/standalone packs.
        let can_discover = full.iter().any(|tool| tool.name == "list_tools");
        let can_discover_tracking = ["todo_write", "task_outcome"]
            .iter()
            .all(|name| full.iter().any(|tool| tool.name == *name));
        full.iter()
            .filter(|tool| {
                !can_discover
                    || self
                        .profile
                        .initial_tools()
                        .contains(&tool.name.as_str())
                    || self.promoted.contains(&tool.name)
            })
            .map(|tool| {
                if tool.name == "list_tools"
                    && self.profile == ToolCapabilityProfile::HeadlessCoding
                    && can_discover_tracking
                {
                    let mut definition = tool.clone();
                    definition.description.push_str(
                        " For task tracking use filter=\"todo_write,task_outcome\" to enable both in one call.",
                    );
                    return definition;
                }
                if can_discover
                    && !self.promoted.contains(&tool.name)
                    && let Some(default) = default_delegation_definition(tool)
                {
                    default
                } else {
                    tool.clone()
                }
            })
            .collect::<Vec<_>>()
            .into()
    }
}

impl HarnessConfig {
    /// Native delegation guidance shared by initial and promoted registry tools.
    pub const SPAWN_SUBAGENT_DESCRIPTION: &str = "Delegate task; inherits model/provider. Waits by default; background/wait_ms override. list_tools(filter=\"spawn_subagent\").";

    /// Attach rich discovery documentation without changing advertisement,
    /// authorization, promotion, or the provider-cache identity.
    pub fn install_tool_discovery_details(&mut self, details: Arc<[ToolDefinition]>) {
        self.tool_discovery_details = Some(details);
    }

    /// Enables the coding surface plus durable/configured discoveries. The
    /// already-installed pack remains the complete authorization ceiling.
    pub fn enable_tool_discovery(&mut self, promoted: Vec<String>) {
        self.enable_tool_discovery_with_profile(ToolCapabilityProfile::Coding, promoted);
    }

    /// Selects an initial capability pack after authorization. Committed and
    /// configured discoveries are still intersected with that full catalog.
    pub fn enable_tool_discovery_with_profile(
        &mut self,
        profile: ToolCapabilityProfile,
        promoted: Vec<String>,
    ) {
        self.tool_exposure = Some(ToolExposure {
            profile,
            promoted: promoted.into_iter().collect(),
            current: self.shared_tool_definitions(),
            fallback: self.full_fallback_tool_definitions(),
        });
        self.enforce_advertised_tool_ceiling = true;
        self.rebuild_tool_exposure();
    }

    /// Called only after installing a new full provider selection. Retain
    /// names, but intersect them again with that selection and its grant.
    pub(super) fn refresh_tool_exposure(&mut self) {
        let current = self.shared_tool_definitions();
        let fallback = self.full_fallback_tool_definitions();
        if let Some(exposure) = &mut self.tool_exposure {
            exposure.current = current;
            exposure.fallback = fallback;
            self.rebuild_tool_exposure();
        } else {
            self.project_tool_catalog();
        }
    }

    fn project_tool_catalog(&mut self) {
        let Some(projection) = &self.tool_catalog_projection else {
            return;
        };
        let tools = self.shared_tool_definitions();
        let current = projection.project(&tools, &tools);
        if let Some(fallback) = self.full_fallback_tool_definitions() {
            let fallback = projection.project(&fallback, &fallback);
            self.provider_tool_fallback_digest = Some(canonical_tool_definitions_digest(&fallback));
            self.provider_tool_fallback_tools.clear();
            self.shared_provider_tool_fallback_tools = Some(fallback);
        }
        self.publish_tool_catalog(current);
    }

    /// Publish every active view together after authorization and exposure.
    /// Preparing a fallback or discovery receipt must never call this method.
    pub(super) fn publish_tool_catalog(&mut self, current: Arc<[ToolDefinition]>) {
        if let Some(projection) = &self.tool_catalog_projection {
            projection.activate(&current);
        }
        let digest = canonical_tool_definitions_digest(&current);
        self.tools.clear();
        self.shared_tools = Some(Arc::clone(&current));
        self.tool_pack_digest = Some(digest.clone());
        if let Some(boundaries) = &mut self.usage_scope.cache_boundaries {
            boundaries.tool_pack = digest;
        }
        if let Some(compactor) = &self.context_compactor
            && let Some(updated) = compactor.with_tool_definitions(current)
        {
            self.context_compactor = Some(updated);
        }
    }

    fn full_fallback_tool_definitions(&self) -> Option<Arc<[ToolDefinition]>> {
        self.shared_provider_tool_fallback_tools
            .clone()
            .or_else(|| {
                (!self.provider_tool_fallback_tools.is_empty())
                    .then(|| self.provider_tool_fallback_tools.clone().into())
            })
    }

    /// The owned standalone path has no provider base from which to rebuild
    /// its catalog. Recover the full snapshot before it clears shared_tools;
    /// the public owned vector was emptied when exposure installed its view.
    pub(super) fn restore_owned_tool_exposure(&mut self) {
        if let Some(exposure) = &self.tool_exposure {
            self.tools = exposure.current.as_ref().to_vec();
        }
    }

    pub(super) fn note_tool_exposure_fallback(&mut self) {
        if let Some(exposure) = &mut self.tool_exposure
            && let Some(fallback) = exposure.fallback.take()
        {
            exposure.current = fallback;
        }
    }

    fn rebuild_tool_exposure(&mut self) {
        let Some(exposure) = &self.tool_exposure else {
            return;
        };
        let select = |full: &[ToolDefinition]| exposure.select(full);
        let project = |full: &[ToolDefinition]| {
            self.tool_catalog_projection
                .as_ref()
                .map(|projection| projection.project(full, &select(full)))
        };
        let projected_current = project(&exposure.current);
        let projected_fallback = exposure.fallback.as_deref().and_then(project);
        let current = select(projected_current.as_deref().unwrap_or(&exposure.current));
        let fallback = projected_fallback
            .as_deref()
            .or(exposure.fallback.as_deref())
            .map(select);
        // Discovery receipts describe the same nested schemas that the next
        // request advertises, without losing the full authorization ceiling.
        if let Some(exposure) = &mut self.tool_exposure {
            if let Some(projected) = projected_current {
                exposure.current = projected;
            }
            if let Some(projected) = projected_fallback {
                exposure.fallback = Some(projected);
            }
        }
        self.provider_tool_fallback_tools.clear();
        self.shared_provider_tool_fallback_tools = fallback;
        self.provider_tool_fallback_digest = self
            .shared_provider_tool_fallback_tools
            .as_deref()
            .map(canonical_tool_definitions_digest);
        self.publish_tool_catalog(current);
    }

    fn discovered_tool_result(&self, args: serde_json::Value) -> BoundedResult {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Request {
            #[serde(default)]
            filter: Option<String>,
        }
        let parsed = serde_json::from_value::<Request>(args)
            .map_err(|error| format!("invalid list_tools arguments: {error}"))
            .and_then(|request| {
                let filter = request.filter.map(|filter| filter.trim().to_owned());
                if filter.as_ref().is_some_and(|filter| filter.len() > 128) {
                    Err("list_tools filter must contain at most 128 bytes".to_owned())
                } else {
                    Ok(filter.filter(|filter| !filter.is_empty()))
                }
            });
        let mut result = BoundedResult {
            preview: String::new(),
            truncated: false,
            truncation: None,
            effects: Vec::new(),
            data: None,
            artifact: None,
            images: Vec::new(),
            cursor: None,
            status: ToolResultStatus::Completed,
            reason: None,
            presentation: None,
            orchestration: None,
        };
        let filter = match parsed {
            Ok(filter) => filter,
            Err(reason) => {
                result.preview = serde_json::json!({"error": reason}).to_string();
                result.status = ToolResultStatus::Rejected;
                result.reason = Some(reason);
                return result;
            }
        };
        let catalog = self.tool_exposure.as_ref().map_or_else(
            || self.tool_definitions(),
            |exposure| exposure.current.as_ref(),
        );
        let Some(filter) = filter else {
            result.preview = serde_json::json!({
                "tools": catalog.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
                "hint": "Call list_tools with a name or keyword filter to describe and enable matching tools for this session."
            }).to_string();
            return result;
        };
        let filter = filter.to_ascii_lowercase();
        // Each comma-separated term keeps the existing exact-name priority.
        // Union in catalog order, so repeated names cannot consume row slots
        // or change the advertised pack's stable order.
        let filters = filter
            .split(',')
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .map(|term| {
                (
                    term,
                    catalog
                        .iter()
                        .any(|tool| tool.name.eq_ignore_ascii_case(term)),
                )
            })
            .collect::<Vec<_>>();
        let matches = catalog
            .iter()
            .map(|tool| {
                self.tool_discovery_details
                    .as_deref()
                    .and_then(|details| details.iter().find(|detail| detail.name == tool.name))
                    .unwrap_or(tool)
            })
            .filter(|tool| {
                filters.iter().any(|(term, exact)| {
                    if *exact {
                        tool.name.eq_ignore_ascii_case(term)
                    } else {
                        tool.name.to_ascii_lowercase().contains(*term)
                            || tool.description.to_ascii_lowercase().contains(*term)
                    }
                })
            })
            .collect::<Vec<_>>();
        // Describe the catalog this receipt will enable, including a union
        // that discovers a wrapper and tool_script together. This projection
        // is pure: admission changes only after the receipt commits below.
        let prospective = self
            .tool_catalog_projection
            .as_ref()
            .and_then(|projection| {
                self.tool_exposure.as_ref().map(|exposure| {
                    let mut future = exposure.clone();
                    future.promoted.extend(
                        matches
                            .iter()
                            .take(DISCOVERY_ROW_CAP)
                            .map(|tool| tool.name.clone()),
                    );
                    projection.project(catalog, &future.select(catalog))
                })
            });
        let matches = matches
            .into_iter()
            .map(|tool| {
                let rich_detail = tool.name != "tool_script"
                    && self
                        .tool_discovery_details
                        .as_deref()
                        .is_some_and(|details| {
                            details.iter().any(|detail| detail.name == tool.name)
                        });
                if rich_detail {
                    tool
                } else {
                    prospective
                        .as_ref()
                        .and_then(|catalog| {
                            catalog.iter().find(|candidate| candidate.name == tool.name)
                        })
                        .unwrap_or(tool)
                }
            })
            .collect::<Vec<_>>();
        let selected = matches
            .iter()
            .take(DISCOVERY_ROW_CAP)
            .copied()
            .collect::<Vec<_>>();
        let hint = if matches.is_empty() {
            "No authorized tool matched; call list_tools without a filter for names."
        } else {
            "These tools are now advertised for the rest of this session."
        };
        result.preview = serde_json::json!({"tools": selected, "hint": hint}).to_string();
        result.data = Some(haider_protocol::tool::ToolResultData::ToolsDiscovered {
            promoted: selected.iter().map(|tool| tool.name.clone()).collect(),
        });
        if matches.len() > DISCOVERY_ROW_CAP {
            let original = serde_json::json!({"tools": matches, "hint": hint}).to_string();
            result.declare_truncation(haider_protocol::tool::ToolTruncation::from_bytes(
                original.as_bytes(),
                0,
            ));
        }
        result
    }

    fn promote_committed_tools(&mut self, result: &BoundedResult) {
        if result.status != ToolResultStatus::Completed {
            return;
        }
        let Some(haider_protocol::tool::ToolResultData::ToolsDiscovered { promoted }) =
            &result.data
        else {
            return;
        };
        let Some(exposure) = &mut self.tool_exposure else {
            return;
        };
        let before = exposure.promoted.len();
        let allowed = promoted
            .iter()
            .filter(|name| exposure.current.iter().any(|tool| &tool.name == *name))
            .cloned()
            .collect::<Vec<_>>();
        exposure.promoted.extend(allowed);
        if before != exposure.promoted.len() {
            self.rebuild_tool_exposure();
        }
    }
}

impl HarnessActor {
    pub(super) async fn complete_list_tools(
        &mut self,
        run_id: &RunId,
        tools: &mut Vec<ToolAccumulator>,
        index: usize,
    ) -> Result<Message, DriveError> {
        let args = parse_tool_args(&tools[index])?;
        let result =
            tools[index].correct_result(self.config.discovered_tool_result(args.as_ref().clone()));
        let call_id = tools[index].call_id.clone();
        self.commit_tool_result_and_completion(run_id, &tools[index], &result)
            .await?;
        // Publication cannot precede the durable receipt, including when
        // a store append fails or the daemon restarts at this boundary.
        self.config.promote_committed_tools(&result);
        let projection = model_tool_result_projection_for_call("list_tools", &result, &call_id);
        tools.remove(index);
        Ok(Message::tool_result(
            call_id,
            projection.preview,
            projection.truncated,
        ))
    }
}

#[cfg(test)]
#[path = "tool_exposure_tests.rs"]
mod tests;
