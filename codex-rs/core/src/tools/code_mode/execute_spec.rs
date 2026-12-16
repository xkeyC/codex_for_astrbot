use codex_code_mode::DeferredToolDiscovery;
use codex_code_mode::ImageDetailVisibility;
use codex_protocol::openai_models::CodeModeToolMessages;
use codex_tools::FreeformTool;
use codex_tools::FreeformToolFormat;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;

/// Fork addition: a much shorter replacement for the generic part of the
/// `exec` description. Tool declarations and deferred-tool guidance that
/// follow it are kept. Enabled by `features.code_mode.compact_exec_description`.
pub(crate) const COMPACT_EXEC_DESCRIPTION: &str = r#"Run JavaScript to call tools and compose their results (async module in a fresh V8 isolate; no Node, file system, network or console).
- Tools are async functions on the global `tools` object, e.g. `await tools.ns__name({...})`. `ALL_TOOLS` lists `{ name, description }` for every tool, including ones not described here.
- Output: `text(value)`, `image(itemOrDataUrl)`, `notify(value)` (sent immediately), `store(key, value)` / `load(key)` (kept across exec calls), `exit()`.
- Optional first line: `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 10000}`. A script still running when it yields continues via `wait`.
- Input is raw JavaScript source, not JSON or markdown fences."#;

/// Replaces the generic template at the start of `description` with the
/// compact text; the deferred-tool guidance and tool sections after it stay.
pub(crate) fn compact_exec_description(
    description: &str,
    default_exec_yield_time_ms: u64,
    image_detail_visibility: ImageDetailVisibility,
    catalog_format: codex_code_mode::ToolCatalogFormat,
    composition: codex_code_mode::SchemaComposition,
    messages: Option<&CodeModeToolMessages>,
) -> String {
    // The generic section alone: no tools, no shared types, and the
    // deferred-tool guidance (an empty override omits it) left in `rest`.
    let messages = CodeModeToolMessages {
        deferred_nested_tools_guidance: Some(String::new().into()),
        ..messages.cloned().unwrap_or_default()
    };
    let (template, _) = codex_code_mode::build_exec_tool_description_and_definitions(
        &[],
        &[],
        &BTreeMap::new(),
        default_exec_yield_time_ms,
        /*code_mode_only*/ false,
        image_detail_visibility,
        DeferredToolDiscovery::Catalog,
        /*incremental_exec_enabled*/ false,
        catalog_format,
        composition,
        Some(&messages),
    );
    if template.is_empty() {
        // A model that supplies no exec text has nothing to replace.
        return description.to_string();
    }
    match description.strip_prefix(template.as_str()) {
        Some(rest) => format!("{COMPACT_EXEC_DESCRIPTION}{rest}"),
        None => description.to_string(),
    }
}

/// Fork addition: `exec` as a plain function tool (`{"code": string}`) for
/// Responses-compatible providers that do not support grammar-constrained
/// custom tools. Enabled by `features.code_mode.exec_as_function_tool`.
pub(crate) fn create_code_mode_function_tool(description: String) -> ToolSpec {
    use codex_tools::JsonSchema;
    use codex_tools::ResponsesApiTool;

    let properties = BTreeMap::from([(
        "code".to_string(),
        JsonSchema::string(Some(
            "Raw JavaScript source. It may start with an optional `// @exec: {...}` pragma line."
                .to_string(),
        )),
    )]);
    let description = description.replace(
        "- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.",
        "- Pass the JavaScript source text in the `code` argument, without markdown code fences.",
    );
    ToolSpec::Function(ResponsesApiTool {
        name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["code".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

/// Fork addition: `exec` as the `run_code({code, description})` function
/// tool offered to open-weight models (`model_provider_options.<id>.open_model`).
/// The call is routed to `exec`; `description` is the program's label.
pub(crate) fn create_run_code_function_tool(description: String) -> ToolSpec {
    use codex_tools::JsonSchema;
    use codex_tools::ResponsesApiTool;

    let properties = BTreeMap::from([
        (
            "code".to_string(),
            JsonSchema::string(Some(
                "The TypeScript program. It may start with an optional `// @exec: {...}` line."
                    .to_string(),
            )),
        ),
        (
            "description".to_string(),
            JsonSchema::string(Some(
                "A short active-voice summary of what the program does.".to_string(),
            )),
        ),
    ]);
    ToolSpec::Function(ResponsesApiTool {
        name: codex_code_mode::RUN_CODE_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["code".to_string(), "description".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

pub(crate) fn create_code_mode_tool(description: String) -> ToolSpec {
    const CODE_MODE_FREEFORM_GRAMMAR: &str = r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;

    ToolSpec::Freeform(FreeformTool {
        name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
        description,
        defer_loading: None,
        format: FreeformToolFormat {
            r#type: "grammar".to_string(),
            syntax: "lark".to_string(),
            definition: CODE_MODE_FREEFORM_GRAMMAR.to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn create_code_mode_tool_matches_expected_spec() {
        assert_eq!(
            create_code_mode_tool("Run JavaScript code.".to_string()),
            ToolSpec::Freeform(FreeformTool {
                name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
                description: "Run JavaScript code.".to_string(),
                defer_loading: None,
                format: FreeformToolFormat {
                    r#type: "grammar".to_string(),
                    syntax: "lark".to_string(),
                    definition: r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#
                    .to_string(),
                },
            })
        );
    }
}

#[cfg(test)]
mod compact_description_tests {
    use super::*;

    #[test]
    fn compact_description_keeps_tool_sections() {
        let visibility = ImageDetailVisibility::Visible;
        let deferred = vec![codex_code_mode::ToolDefinition {
            name: "astrbot__x".to_string(),
            tool_name: codex_tools::ToolName::plain("astrbot__x"),
            description: "x".to_string(),
            kind: codex_code_mode::CodeModeToolKind::Function,
            signature: None,
            input_schema: None,
            input_schema_max_bytes: None,
            output_schema: None,
        }];
        for (code_mode_only, discovery) in [
            (true, DeferredToolDiscovery::Catalog),
            (true, DeferredToolDiscovery::RankedSearch),
            (false, DeferredToolDiscovery::Catalog),
            (false, DeferredToolDiscovery::RankedSearch),
        ] {
            let (full, _) = codex_code_mode::build_exec_tool_description_and_definitions(
                &[],
                &deferred,
                &BTreeMap::new(),
                codex_code_mode::DEFAULT_EXEC_YIELD_TIME_MS,
                code_mode_only,
                visibility,
                discovery,
                /*incremental_exec_enabled*/ false,
                codex_code_mode::ToolCatalogFormat::Legacy,
                codex_code_mode::SchemaComposition::Legacy,
                /*messages*/ None,
            );
            let compact = compact_exec_description(
                &full,
                codex_code_mode::DEFAULT_EXEC_YIELD_TIME_MS,
                visibility,
                codex_code_mode::ToolCatalogFormat::Legacy,
                codex_code_mode::SchemaComposition::Legacy,
                /*messages*/ None,
            );
            assert!(compact.starts_with(COMPACT_EXEC_DESCRIPTION));
            assert!(compact.contains("ALL_TOOLS"));
            // The deferred-tool guidance stays.
            assert!(
                compact.contains("Tool availability can change between calls."),
                "{code_mode_only} {discovery:?}"
            );
            if !code_mode_only && discovery == DeferredToolDiscovery::RankedSearch {
                assert!(compact.contains(codex_code_mode::TOOL_SEARCH_GUIDANCE));
            }
            assert!(
                compact.len() < full.len() / 2,
                "{} vs {}",
                compact.len(),
                full.len()
            );
        }
    }
}
