//! The registry described for programs and language models (docs/ai-guide.md §1, §2).

use crate::{
    auth::{self, Caller},
    error::{CODES, Result},
    event::TYPES,
    http::{Body, Response, reply},
    ops::{At, Call, Danger, Later, OPERATIONS, Operation, Run},
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

const DOC: &str = include_str!("../../../docs/ai-guide.md");
pub const MAX_GUIDE: usize = 32 * 1024;

/// The fixed text, which lives in the documentation.
fn fixed() -> &'static str {
    let start = DOC.find("```markdown\n# Trove").expect("the guide's text is in docs/ai-guide.md") + 12;
    let end = DOC[start..].find("\n```").expect("the block ends") + start;
    &DOC[start..end]
}

fn warning(d: Danger) -> &'static str {
    match d {
        Danger::Read => "READ",
        Danger::Low => "LOW",
        Danger::High => "HIGH: ask a person first",
    }
}

pub fn guide() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| {
        let (first, recipes) = fixed().split_once("## Recipes").expect("the guide has recipes");
        let mut t = first.to_string();
        t += "## Operations\n\nParameters in {braces} are part of the address. For GET and DELETE the others go in the query, otherwise in a JSON body.\n";
        for o in OPERATIONS.iter().filter(|o| o.tool) {
            t += &format!("\n### {} — {}\n{} {} · needs {}\n{}\n", o.name, warning(o.danger), o.method, o.path, o.who.0, o.about);
            for p in o.params {
                t += &format!("- {}{}: {}\n", p.name, p.words(), p.about);
            }
            t += &format!("Returns: {}\n", o.returns);
        }
        t += "\n## Recipes";
        t += recipes;
        t += "\n\n## Event types\n\n";
        for (name, about) in TYPES {
            t += &format!("- {name}: {about}\n");
        }
        t += "\n## Error codes\n\n";
        for (code, status, about) in CODES {
            t += &format!("- {code} ({status}): {about}\n");
        }
        t
    })
}

pub fn get_ai_guide(_: Call, _: Body) -> Later<Response> {
    Box::pin(async { Ok(reply(200, "text/markdown; charset=utf-8", guide())) })
}

fn input_schema(o: &Operation) -> Value {
    let props: Map<String, Value> = o.params.iter().map(|p| (p.name.into(), p.schema())).collect();
    let need: Vec<&str> = o.params.iter().filter(|p| p.need).map(|p| p.name).collect();
    json!({"type": "object", "properties": props, "required": need, "additionalProperties": false})
}

/// Whether a key could use an operation at all.
fn usable(o: &Operation, w: &Caller, roles: &[String], may: bool) -> bool {
    let need = o.who.0.split(',').next().unwrap_or("");
    need.split(" or ").any(|p| match auth::role_rank(p) {
        0 => p == "any" || w.has(p) || (p == crate::superadmin::SCOPE && may),
        rank if rank == auth::role_rank("viewer") && w.admin() => true,
        rank => roles.iter().any(|r| auth::role_rank(r) >= rank),
    })
}

/// The tools a key may use, in the form of an MCP tool list.
pub fn tools(w: &Caller, c: &Connection, extra: bool) -> Result<Vec<Value>> {
    let mut roles: Vec<String> = auth::roles(c, &w.key_id)?.into_values().collect();
    roles.extend(crate::shares::held(c, &w.key_id)?.into_values().map(|s| s.1));
    let may = crate::superadmin::may(c, w)?;
    Ok(OPERATIONS
        .iter()
        .filter(|o| o.tool && usable(o, w, &roles, may))
        .map(|o| {
            let mut v = json!({
                "name": o.name,
                "description": format!("{}. {} Returns: {}", warning(o.danger), o.about, o.returns),
                "inputSchema": input_schema(o),
                "annotations": {
                    "title": o.title(), "readOnlyHint": o.danger == Danger::Read, "destructiveHint": o.danger == Danger::High,
                    "idempotentHint": matches!(o.method, "GET" | "PUT" | "DELETE" | "PATCH"), "openWorldHint": false,
                },
            });
            if extra {
                v["x-trove"] = json!({"danger": o.danger.as_str(), "method": o.method, "path": o.path, "who": o.who.0});
            }
            v
        })
        .collect())
}

pub fn list_tools(call: &Call, c: &Connection) -> Result<Value> {
    Ok(json!({"tools": tools(call.who(), c, true)?}))
}

pub fn openapi() -> Value {
    let mut paths: Map<String, Value> = Map::new();
    for o in OPERATIONS {
        let params: Vec<Value> = o
            .params
            .iter()
            .filter(|p| p.at != At::Body)
            .map(|p| {
                let mut schema = p.schema();
                if let Some(s) = schema.as_object_mut() {
                    s.remove("description");
                }
                json!({"name": p.name, "in": if p.at == At::Path { "path" } else { "query" }, "required": p.need,
                    "description": p.about, "schema": schema})
            })
            .collect();
        let body: Vec<_> = o.params.iter().filter(|p| p.at == At::Body).collect();
        let raw = matches!(o.run, Run::Raw(_));
        let mut v = json!({
            "operationId": o.name, "summary": o.title(), "description": o.about, "parameters": params,
            "x-trove-danger": o.danger.as_str(), "x-trove-who": o.who.0, "x-trove-tool": o.tool,
            "responses": {
                "200": {"description": o.returns},
                "default": {"description": "An error", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}},
            },
        });
        if o.who.public() {
            v["security"] = json!([]);
        }
        if o.name == "upload_file" {
            v["requestBody"] = json!({"required": true, "content": {"application/octet-stream": {"schema": {"type": "string", "format": "binary"}}}});
        } else if o.name == "upload_blocks" {
            v["requestBody"] = json!({"required": true, "content": {"application/octet-stream": {"schema": {"type": "string", "format": "binary",
                "description": "Frames; see docs/protocol.md §4"}}}});
        } else if !body.is_empty() {
            let props: Map<String, Value> = body.iter().map(|p| (p.name.into(), p.schema())).collect();
            let need: Vec<&str> = body.iter().filter(|p| p.need).map(|p| p.name).collect();
            v["requestBody"] = json!({"required": !need.is_empty(), "content": {"application/json": {"schema":
                {"type": "object", "properties": props, "required": need}}}});
        } else if raw && matches!(o.method, "POST" | "PUT") && o.name != "create_snapshot" {
            v["requestBody"] =
                json!({"required": true, "content": {"application/json": {"schema": {"type": "object"}}}});
        }
        let at = paths.entry(o.path.to_string()).or_insert_with(|| json!({}));
        at[o.method.to_ascii_lowercase()] = v;
    }
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Trove", "version": env!("CARGO_PKG_VERSION"),
            "description": "Self-hosted file sync. GET /ai-guide explains it in one page."},
        "security": [{"key": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {"key": {"type": "http", "scheme": "bearer", "description": "A key secret or a device token"}},
            "schemas": {"Error": {"type": "object", "properties": {"error": {"type": "object", "properties": {
                "code": {"type": "string", "enum": CODES.iter().map(|c| c.0).collect::<Vec<_>>()},
                "message": {"type": "string"}, "hint": {"type": "string"}, "request_id": {"type": "string"}},
                "required": ["code", "message", "request_id"]}}, "required": ["error"]}},
        },
    })
}

pub fn get_openapi(_: &Call, _: &Connection) -> Result<Value> {
    Ok(openapi())
}
