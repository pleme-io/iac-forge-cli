use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use iac_forge::{IacProvider, IacResource, ProviderSpec, ResourceSpec, resolve_provider, resolve_resource};
use openapi_forge::Spec;
use serde::Serialize;
use takumi::ResolvedSpec;

pub const PROVIDER_FILE: &str = "provider.toml";

#[derive(Debug, Serialize)]
pub struct Parts {
    pub resolved: ResolvedSpec,
    pub families: Vec<IacResource>,
    pub provider: IacProvider,
    pub catalog: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, String>,
}

pub fn catalog_files(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    files.sort();
    if !files.iter().any(|f| f.file_name().is_some_and(|n| n == PROVIDER_FILE)) {
        return Err(format!("{} has no {PROVIDER_FILE}", dir.display()).into());
    }
    Ok(files)
}

pub fn groups_by(spec: &sekkei::OpenApiSpec, key: &str) -> BTreeMap<String, String> {
    sekkei::all_operations(spec)
        .into_iter()
        .filter_map(|(_, _, op)| {
            let id = op.operation_id.clone()?;
            let v = op.extensions.get(key)?.as_str()?.to_string();
            Some((id, v))
        })
        .collect()
}

pub fn parts(
    spec: &Path,
    overlay: Option<&Path>,
    catalog: &Path,
    group_by: Option<&str>,
) -> Result<Parts, Box<dyn std::error::Error>> {
    let annotated = sekkei::load_spec_with_overlay(spec, overlay)?;
    let groups = group_by.map(|k| groups_by(&annotated, k)).unwrap_or_default();
    let resolved = takumi::resolve(&annotated);
    let api = Spec::load(spec)?;
    let files = catalog_files(catalog)?;
    let provider_spec = ProviderSpec::load(&catalog.join(PROVIDER_FILE))?;
    let mut families = Vec::new();
    for file in files.iter().filter(|f| f.file_name().is_none_or(|n| n != PROVIDER_FILE)) {
        let resource = ResourceSpec::load(file)?;
        if resource.is_action() {
            return Err(format!("{}: an action is not a family", file.display()).into());
        }
        resource.validate(&api).map_err(|e| format!("{}: {e}", file.display()))?;
        let family = resolve_resource(&resource, &api, &provider_spec.defaults)
            .map_err(|e| format!("{}: {e}", file.display()))?;
        families.push(family);
    }
    families.sort_by(|a, b| a.name.cmp(&b.name));
    let provider = resolve_provider(&provider_spec);
    let catalog = files
        .iter()
        .filter_map(|f| f.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .collect();
    Ok(Parts {
        resolved,
        families,
        provider,
        catalog,
        groups,
    })
}

pub fn run(
    spec: &Path,
    overlay: Option<&Path>,
    catalog: &Path,
    group_by: Option<&str>,
    output: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let p = parts(spec, overlay, catalog, group_by)?;
    let text = serde_json::to_string(&p)?;
    match output {
        Some(path) => fs::write(path, text)?,
        None => println!("{text}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const SPEC: &str = r##"{
  "openapi": "3.0.0",
  "info": {"title": "t", "version": "1"},
  "paths": {
    "/things": {"post": {"operationId": "createThing",
      "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ThingInput"}}}},
      "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}}}}},
    "/things/{id}": {"get": {"operationId": "getThing",
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
      "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}}}},
      "delete": {"operationId": "deleteThing",
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
      "responses": {"204": {"description": "gone"}}}}
  },
  "components": {"schemas": {
    "Thing": {"type": "object", "required": ["id", "name"], "properties": {"id": {"type": "string"}, "name": {"type": "string"}}},
    "ThingInput": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}
  }}
}"##;

    const OVERLAY: &str = r#"{"overlay": "1.0.0", "info": {"title": "o", "version": "1"}, "actions": [
  {"target": "$.paths['/things'].post", "update": {"x-teom-family": {"family": "things", "role": "create"}}},
  {"target": "$.components.schemas.Thing.properties.id", "update": {"x-teom-data": ["identity"]}}
]}"#;

    const PROVIDER: &str = "[provider]\nname = \"things\"\ndescription = \"d\"\nversion = \"1.0.0\"\nsdk_import = \"\"\n\n[platforms.teom.families.things]\nentity = \"Thing\"\n";

    const THINGS: &str = "[resource]\nname = \"things\"\ndescription = \"t\"\ncategory = \"things\"\n\n[crud]\ncreate_endpoint = \"/things\"\ncreate_schema = \"ThingInput\"\nread_endpoint = \"/things/{id}\"\nread_schema = \"Thing\"\nread_response_schema = \"Thing\"\ndelete_endpoint = \"/things/{id}\"\ndelete_schema = \"Thing\"\n\n[identity]\nid_field = \"id\"\nimport_field = \"id\"\n";

    fn fixture(with_provider: bool) -> TempDir {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("openapi.json"), SPEC).unwrap();
        fs::write(dir.path().join("overlay.json"), OVERLAY).unwrap();
        let cat = dir.path().join("catalog");
        fs::create_dir_all(&cat).unwrap();
        fs::write(cat.join("things.toml"), THINGS).unwrap();
        if with_provider {
            fs::write(cat.join(PROVIDER_FILE), PROVIDER).unwrap();
        }
        dir
    }

    #[test]
    fn parts_carry_overlay_extensions_families_and_platform_config() {
        let dir = fixture(true);
        let p = parts(
            &dir.path().join("openapi.json"),
            Some(&dir.path().join("overlay.json")),
            &dir.path().join("catalog"),
            None,
        )
        .unwrap();
        let v = serde_json::to_value(&p).unwrap();
        let create = p.resolved.find_operation("createThing").unwrap();
        assert_eq!(create.extensions["x-teom-family"]["role"], "create");
        assert!(p.resolved.find_operation("getThing").unwrap().extensions.is_empty());
        assert_eq!(p.resolved.schemas["Thing"].fields[0].extensions["x-teom-data"][0], "identity");
        assert_eq!(p.families.len(), 1);
        assert_eq!(p.families[0].name, "things");
        assert_eq!(v["provider"]["platform_config"]["teom"]["families"]["things"]["entity"], "Thing");
        assert_eq!(p.catalog, vec![PROVIDER_FILE.to_string(), "things.toml".to_string()]);
        assert!(p.groups.is_empty());
        assert!(v.get("groups").is_none());
    }

    #[test]
    fn without_an_overlay_the_extensions_are_empty() {
        let dir = fixture(true);
        let p = parts(&dir.path().join("openapi.json"), None, &dir.path().join("catalog"), None).unwrap();
        assert!(p.resolved.operations.iter().all(|o| o.extensions.is_empty()));
    }

    #[test]
    fn a_catalog_without_a_provider_is_refused() {
        let dir = fixture(false);
        assert!(parts(&dir.path().join("openapi.json"), None, &dir.path().join("catalog"), None).is_err());
    }

    #[test]
    fn an_overlay_target_that_misses_is_refused() {
        let dir = fixture(true);
        fs::write(
            dir.path().join("overlay.json"),
            r#"{"overlay": "1.0.0", "actions": [{"target": "$.paths['/nope'].post", "update": {}}]}"#,
        )
        .unwrap();
        assert!(
            parts(
                &dir.path().join("openapi.json"),
                Some(&dir.path().join("overlay.json")),
                &dir.path().join("catalog"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn group_by_records_each_operations_string_extension() {
        let dir = fixture(true);
        let spec = SPEC.replacen("\"operationId\": \"createThing\",", "\"operationId\": \"createThing\", \"x-docs-category\": \"Things\",", 1);
        fs::write(dir.path().join("openapi.json"), spec).unwrap();
        let p = parts(&dir.path().join("openapi.json"), None, &dir.path().join("catalog"), Some("x-docs-category")).unwrap();
        assert_eq!(p.groups.len(), 1);
        assert_eq!(p.groups["createThing"], "Things");
        assert!(p.resolved.find_operation("createThing").unwrap().extensions.is_empty());
    }
}
