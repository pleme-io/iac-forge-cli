use std::fs;
use std::path::{Path, PathBuf};

use colored::Colorize;
use iac_forge::sexpr::{SExpr, ToSExpr};
use iac_forge::{
    Backend, DataSourceSpec, ProviderSpec, ResourceSpec, resolve_action, resolve_data_source,
    resolve_provider, resolve_resource,
};
use openapi_forge::Spec;

use crate::BackendChoice;
use crate::commands::generation_lock::{self, Files, Row};
#[cfg(feature = "terraform")]
use crate::helpers_template;

pub struct Inputs<'a> {
    pub backend: &'a BackendChoice,
    pub spec_path: &'a Path,
    pub resources_dir: &'a Path,
    pub output_dir: &'a Path,
    pub provider_path: Option<&'a Path>,
    pub data_sources_dir: Option<&'a Path>,
    pub stamp: bool,
    pub seams: &'a [PathBuf],
    pub quiet: bool,
}

pub struct Rendered {
    pub files: Files,
    pub rows: Vec<Row>,
    pub resource_count: usize,
    pub data_source_count: usize,
    pub action_count: usize,
}

/// Run the generate command for the given backend.
///
/// # Errors
///
/// Returns an error if spec loading, resolution, or code generation fails.
pub fn run(
    backend: &BackendChoice,
    spec_path: &Path,
    resources_dir: &Path,
    output_dir: &Path,
    provider_path: Option<&Path>,
    data_sources_dir: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_locked(
        &Inputs {
            backend,
            spec_path,
            resources_dir,
            output_dir,
            provider_path,
            data_sources_dir,
            stamp: false,
            seams: &[],
            quiet: false,
        },
        None,
    )
}

/// Generate, write every rendered file, and write the generation lock when one is named.
///
/// # Errors
///
/// Returns an error if rendering fails or a file cannot be written.
pub fn run_locked(
    inputs: &Inputs<'_>,
    lock_path: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let rendered = render(inputs)?;
    let output_dir = inputs.output_dir;
    fs::create_dir_all(output_dir)?;

    if let Some(lock_path) = lock_path {
        if let Some(previous) = generation_lock::Lock::read(lock_path)? {
            let current: std::collections::BTreeSet<PathBuf> = rendered.files.keys().cloned().collect();
            for stale in previous.paths().difference(&current).filter(|p| !inputs.seams.contains(p)) {
                let path = output_dir.join(stale);
                if path.exists() {
                    fs::remove_file(&path)?;
                    println!("  {} {}", "-x".yellow(), stale.display());
                }
            }
        }
    }

    for (rel, bytes) in &rendered.files {
        let out_path = output_dir.join(rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&out_path, bytes)?;
        println!("  {} {}", "->".green(), rel.display());
    }

    if let Some(lock_path) = lock_path {
        let lock = generation_lock::Lock::new(rendered.rows.clone());
        fs::write(lock_path, lock.to_bytes()?)?;
        println!("  {} {}", "=>".blue().bold(), lock_path.display());
    }

    let ds_msg = if rendered.data_source_count == 0 {
        String::new()
    } else {
        format!(" + {} data source(s)", rendered.data_source_count)
    };
    let action_msg = if rendered.action_count == 0 {
        String::new()
    } else {
        format!(" + {} action(s)", rendered.action_count)
    };
    println!(
        "\n{} Generated artifacts for {} resource(s){ds_msg}{action_msg} with backend: {}",
        "done".green().bold(),
        rendered.resource_count,
        inputs.backend,
    );

    Ok(())
}

/// Render every artifact in memory, keyed by its path relative to the output directory.
///
/// # Errors
///
/// Returns an error if spec loading, resolution, or code generation fails.
pub fn render(inputs: &Inputs<'_>) -> Result<Rendered, Box<dyn std::error::Error>> {
    let quiet = inputs.quiet;
    let spec_path = inputs.spec_path;
    let resources_dir = inputs.resources_dir;
    let say = |msg: String| {
        if !quiet {
            println!("{msg}");
        }
    };
    let warn = |msg: String| {
        if !quiet {
            eprintln!("{msg}");
        }
    };

    say(format!(
        "{} Loading OpenAPI spec from {}",
        "=>".blue().bold(),
        spec_path.display()
    ));
    let spec_bytes = fs::read(spec_path)?;
    let api = Spec::load(spec_path)?;

    let provider_spec = if let Some(p) = inputs.provider_path {
        ProviderSpec::load(p)?
    } else {
        let provider_toml = resources_dir
            .parent()
            .unwrap_or(resources_dir)
            .join("provider.toml");
        if provider_toml.exists() {
            ProviderSpec::load(&provider_toml)?
        } else {
            return Err("No provider.toml found. Use --provider to specify one.".into());
        }
    };

    let iac_provider = resolve_provider(&provider_spec);

    let resource_files = find_toml_files(resources_dir)?;
    say(format!(
        "{} Found {} resource specs",
        "=>".blue().bold(),
        resource_files.len()
    ));

    let mut iac_resources = Vec::new();
    let mut iac_actions = Vec::new();
    let mut skipped = 0;

    for file in &resource_files {
        let resource = ResourceSpec::load(file)?;

        if let Err(e) = resource.validate(&api) {
            warn(format!("{} {}: {e}", "warning:".yellow().bold(), file.display()));
            skipped += 1;
            continue;
        }

        if resource.is_action() {
            match resolve_action(&resource, &api, &provider_spec.defaults) {
                Ok(iac_action) => {
                    say(format!("  {} Resolved action {}", "->".green(), iac_action.name));
                    iac_actions.push(iac_action);
                }
                Err(e) => {
                    warn(format!("{} {}: {e}", "warning:".yellow().bold(), file.display()));
                    skipped += 1;
                }
            }
            continue;
        }

        match resolve_resource(&resource, &api, &provider_spec.defaults) {
            Ok(iac_resource) => {
                say(format!("  {} Resolved {}", "->".green(), iac_resource.name));
                iac_resources.push(iac_resource);
            }
            Err(e) => {
                warn(format!("{} {}: {e}", "warning:".yellow().bold(), file.display()));
                skipped += 1;
            }
        }
    }

    if skipped > 0 {
        warn(format!(
            "{} {skipped} resource(s) skipped due to validation/resolution errors",
            "warning:".yellow().bold()
        ));
    }

    let mut iac_data_sources = Vec::new();
    if let Some(ds_dir) = inputs.data_sources_dir {
        if ds_dir.exists() {
            let ds_files = find_toml_files(ds_dir)?;
            say(format!(
                "{} Found {} data source specs",
                "=>".blue().bold(),
                ds_files.len()
            ));
            for file in &ds_files {
                let ds_spec = DataSourceSpec::load(file)?;
                match resolve_data_source(&ds_spec, &api, &provider_spec.defaults) {
                    Ok(ds) => {
                        say(format!("  {} Resolved data source {}", "->".green(), ds.name));
                        iac_data_sources.push(ds);
                    }
                    Err(e) => {
                        warn(format!("{} {}: {e}", "warning:".yellow().bold(), file.display()));
                    }
                }
            }
        }
    }

    let ir_hash = SExpr::List(vec![
        iac_provider.to_sexpr(),
        SExpr::List(iac_resources.iter().map(ToSExpr::to_sexpr).collect()),
        SExpr::List(iac_data_sources.iter().map(ToSExpr::to_sexpr).collect()),
        SExpr::List(iac_actions.iter().map(ToSExpr::to_sexpr).collect()),
    ])
    .content_hash()
    .to_hex();
    let spec_name = spec_path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let spec_hash = generation_lock::blake3_hex(&spec_bytes);

    let backends = match inputs.backend {
        BackendChoice::Terraform => vec![BackendChoice::Terraform],
        BackendChoice::Pulumi => vec![BackendChoice::Pulumi],
        BackendChoice::Crossplane => vec![BackendChoice::Crossplane],
        BackendChoice::Ansible => vec![BackendChoice::Ansible],
        BackendChoice::Pangea => vec![BackendChoice::Pangea],
        BackendChoice::Steampipe => vec![BackendChoice::Steampipe],
        BackendChoice::Helm => vec![BackendChoice::Helm],
        BackendChoice::All => vec![
            BackendChoice::Terraform,
            BackendChoice::Pulumi,
            BackendChoice::Crossplane,
            BackendChoice::Ansible,
            BackendChoice::Pangea,
            BackendChoice::Steampipe,
            BackendChoice::Helm,
        ],
    };

    let mut files = Files::new();
    let mut rows = Vec::new();

    for target in &backends {
        let prefix = if matches!(inputs.backend, BackendChoice::All) {
            PathBuf::from(target.to_string())
        } else {
            PathBuf::new()
        };

        say(format!(
            "\n{} Generating {} artifacts in {}",
            "=>".blue().bold(),
            target,
            inputs.output_dir.join(&prefix).display()
        ));

        let target_files = render_for_backend(
            target,
            &api,
            spec_path,
            &provider_spec,
            &iac_provider,
            &iac_resources,
            &iac_data_sources,
            &iac_actions,
            &resource_files,
            &inputs.output_dir.join(&prefix),
            &warn,
        )?;

        let mut row_files = Files::new();
        let mut row_seams = Vec::new();
        for (rel, bytes) in target_files {
            let path = prefix.join(&rel);
            if inputs.seams.contains(&path) {
                row_seams.push(path);
                continue;
            }
            let bytes = if inputs.stamp {
                generation_lock::stamp(&path, &bytes)
            } else {
                bytes
            };
            row_files.insert(path, bytes);
        }
        rows.push(Row::new(
            target.to_string(),
            spec_name.clone(),
            spec_hash.clone(),
            ir_hash.clone(),
            &row_files,
        ).with_seams(&row_seams));
        files.extend(row_files);
    }

    Ok(Rendered {
        files,
        rows,
        resource_count: iac_resources.len(),
        data_source_count: iac_data_sources.len(),
        action_count: iac_actions.len(),
    })
}

#[allow(clippy::too_many_arguments)]
fn render_for_backend(
    backend: &BackendChoice,
    api: &Spec,
    spec_path: &Path,
    provider_spec: &ProviderSpec,
    iac_provider: &iac_forge::IacProvider,
    iac_resources: &[iac_forge::IacResource],
    iac_data_sources: &[iac_forge::IacDataSource],
    iac_actions: &[iac_forge::IacAction],
    resource_files: &[PathBuf],
    output_dir: &Path,
    warn: &dyn Fn(String),
) -> Result<Files, Box<dyn std::error::Error>> {
    match backend {
        BackendChoice::Terraform => {
            #[cfg(feature = "terraform")]
            {
                if !iac_actions.is_empty() {
                    warn(format!(
                        "{} terraform backend: skipping {} action(s) (no action codegen yet)",
                        "warning:".yellow().bold(),
                        iac_actions.len()
                    ));
                }
                render_terraform(api, provider_spec, iac_data_sources, resource_files, output_dir, warn)
            }
            #[cfg(not(feature = "terraform"))]
            {
                let _ = (api, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("terraform backend not compiled in — enable the 'terraform' feature".into())
            }
        }
        BackendChoice::Pulumi => {
            #[cfg(feature = "pulumi")]
            {
                let _ = (api, spec_path, provider_spec, resource_files, output_dir, warn);
                render_via_backend(
                    &pulumi_forge::PulumiBackend::new(),
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )
            }
            #[cfg(not(feature = "pulumi"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("pulumi backend not yet available — pulumi-forge crate pending".into())
            }
        }
        BackendChoice::Crossplane => {
            #[cfg(feature = "crossplane")]
            {
                let _ = (api, provider_spec, resource_files, output_dir);
                let body_sigs = match crossplane_forge::body_signatures::BodySigMap::from_openapi_json_path(spec_path) {
                    Ok(map) => Some(std::sync::Arc::new(map)),
                    Err(e) => {
                        warn(format!("warning: M6.4 body signature load failed ({e}); falling back to opt-in mode"));
                        None
                    }
                };
                let backend = crossplane_forge::CrossplaneBackend::default()
                    .with_body_sigs(body_sigs);
                render_via_backend(
                    &backend,
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )
            }
            #[cfg(not(feature = "crossplane"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("crossplane backend not yet available — crossplane-forge crate pending".into())
            }
        }
        BackendChoice::Ansible => {
            #[cfg(feature = "ansible")]
            {
                let _ = (api, spec_path, provider_spec, resource_files, output_dir, warn);
                let backend = ansible_forge::AnsibleBackend::new();
                let mut files = render_via_backend(
                    &backend,
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )?;
                for artifact in backend.generate_provider_with_actions(iac_provider, iac_resources, iac_data_sources, iac_actions)? {
                    files.insert(PathBuf::from(&artifact.path), artifact.content.into_bytes());
                }
                Ok(files)
            }
            #[cfg(not(feature = "ansible"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("ansible backend not yet available — ansible-forge crate pending".into())
            }
        }
        BackendChoice::Pangea => {
            #[cfg(feature = "pangea")]
            {
                let _ = (api, spec_path, provider_spec, resource_files, output_dir, warn);
                render_via_backend(
                    &pangea_forge::PangeaBackend,
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )
            }
            #[cfg(not(feature = "pangea"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("pangea backend not yet available — pangea-forge crate pending".into())
            }
        }
        BackendChoice::Steampipe => {
            #[cfg(feature = "steampipe")]
            {
                let _ = (api, spec_path, provider_spec, resource_files, output_dir, warn);
                render_via_backend(
                    &steampipe_forge::SteampipeBackend,
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )
            }
            #[cfg(not(feature = "steampipe"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("steampipe backend not compiled in — enable the 'steampipe' feature".into())
            }
        }
        BackendChoice::Helm => {
            #[cfg(feature = "helm")]
            {
                let _ = (api, spec_path, provider_spec, resource_files, output_dir, warn);
                render_via_backend(
                    &helm_forge::HelmBackend::default(),
                    iac_provider,
                    iac_resources,
                    iac_data_sources,
                    iac_actions,
                )
            }
            #[cfg(not(feature = "helm"))]
            {
                let _ = (api, spec_path, provider_spec, iac_provider, iac_resources, iac_data_sources, iac_actions, resource_files, output_dir, warn);
                Err("helm backend not compiled in — enable the 'helm' feature".into())
            }
        }
        BackendChoice::All => unreachable!("All is expanded before calling this function"),
    }
}

/// Render using the iac-forge Backend trait (for Pulumi, Crossplane, Ansible, etc.).
#[allow(dead_code)]
fn render_via_backend(
    backend: &dyn Backend,
    iac_provider: &iac_forge::IacProvider,
    iac_resources: &[iac_forge::IacResource],
    iac_data_sources: &[iac_forge::IacDataSource],
    iac_actions: &[iac_forge::IacAction],
) -> Result<Files, Box<dyn std::error::Error>> {
    let mut files = Files::new();
    let mut put = |artifacts: Vec<iac_forge::GeneratedArtifact>| {
        for artifact in artifacts {
            files.insert(PathBuf::from(&artifact.path), artifact.content.into_bytes());
        }
    };

    for resource in iac_resources {
        put(backend.generate_resource(resource, iac_provider)?);
        put(backend.generate_test(resource, iac_provider)?);
    }
    for ds in iac_data_sources {
        put(backend.generate_data_source(ds, iac_provider)?);
    }
    for action in iac_actions {
        put(backend.generate_action(action, iac_provider)?);
    }
    put(backend.generate_provider(iac_provider, iac_resources, iac_data_sources)?);

    Ok(files)
}

/// Render the Terraform provider using the terraform-forge codegen path.
///
/// Uses the complete `terraform_forge::generate_resource()` API which produces
/// full CRUD Go files (Create/Read/Update/Delete/ImportState), tests, and
/// provider registration.
#[cfg(feature = "terraform")]
fn render_terraform(
    api: &Spec,
    provider_spec: &ProviderSpec,
    iac_data_sources: &[iac_forge::IacDataSource],
    resource_files: &[PathBuf],
    output_dir: &Path,
    warn: &dyn Fn(String),
) -> Result<Files, Box<dyn std::error::Error>> {
    let tf_provider = terraform_forge::ProviderSpec {
        provider: terraform_forge::ProviderMeta {
            name: provider_spec.provider.name.clone(),
            description: provider_spec.provider.description.clone(),
            version: provider_spec.provider.version.clone(),
            sdk_import: provider_spec.provider.sdk_import.clone(),
        },
        auth: terraform_forge::AuthConfig {
            token_field: provider_spec.auth.token_field.clone(),
            env_var: provider_spec.auth.env_var.clone(),
            gateway_url_field: provider_spec.auth.gateway_url_field.clone(),
            gateway_env_var: provider_spec.auth.gateway_env_var.clone(),
        },
        defaults: terraform_forge::ProviderDefaults {
            skip_fields: provider_spec.defaults.skip_fields.clone(),
        },
    };

    let defaults = tf_provider.defaults.clone();
    let sdk_import = &tf_provider.provider.sdk_import;
    let resources_out = PathBuf::from("resources");

    let mut files = Files::new();
    let mut type_names = Vec::new();
    let mut tf_names = Vec::new();
    let mut skipped = 0;

    for file in resource_files {
        if ResourceSpec::load(file)?.is_action() {
            continue;
        }
        let resource = terraform_forge::ResourceSpec::load(file)?;

        if let Err(e) = resource.validate(api) {
            warn(format!("{} {}: {e}", "warning:".yellow().bold(), file.display()));
            skipped += 1;
            continue;
        }

        let generated =
            terraform_forge::generate_resource(&resource, api, &defaults, sdk_import)?;

        type_names.push(generated.resource_type_name.clone());
        tf_names.push(resource.resource.name.clone());

        let override_path = output_dir.join("overrides").join(&generated.file_name);
        let code = if override_path.exists() {
            warn(format!(
                "  {} Override exists, skipping: {}",
                "!!".yellow(),
                generated.file_name
            ));
            fs::read(&override_path)?
        } else {
            generated.go_code.into_bytes()
        };
        files.insert(resources_out.join(&generated.file_name), code);

        let test = terraform_forge::generate_test(&resource);
        files.insert(resources_out.join(&test.file_name), test.go_code.into_bytes());
    }

    if skipped > 0 {
        warn(format!(
            "{} {skipped} resource(s) skipped due to validation errors",
            "warning:".yellow().bold()
        ));
    }

    let data_source_names: Vec<String> = iac_data_sources.iter().map(|ds| ds.name.clone()).collect();
    let provider_code =
        terraform_forge::generate_provider(&tf_provider, &type_names, &tf_names, &data_source_names);
    files.insert(PathBuf::from("provider/provider.go"), provider_code.into_bytes());
    files.insert(resources_out.join("helpers.go"), helpers_template::HELPERS_GO.as_bytes().to_vec());

    Ok(files)
}

fn find_toml_files(dir: &Path) -> Result<Vec<std::path::PathBuf>, Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    if dir.is_dir() {
        for entry in glob::glob(&format!("{}/**/*.toml", dir.display()))? {
            files.push(entry?);
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn backend_choice_display() {
        assert_eq!(BackendChoice::Terraform.to_string(), "terraform");
        assert_eq!(BackendChoice::Pulumi.to_string(), "pulumi");
        assert_eq!(BackendChoice::Crossplane.to_string(), "crossplane");
        assert_eq!(BackendChoice::Ansible.to_string(), "ansible");
        assert_eq!(BackendChoice::Pangea.to_string(), "pangea");
        assert_eq!(BackendChoice::Steampipe.to_string(), "steampipe");
        assert_eq!(BackendChoice::Helm.to_string(), "helm");
        assert_eq!(BackendChoice::All.to_string(), "all");
    }

    #[test]
    fn backend_choice_all_contains_all_backends() {
        let all_backends = match &BackendChoice::All {
            BackendChoice::All => {
                let mut v = Vec::new();
                v.push(BackendChoice::Terraform);
                v.push(BackendChoice::Pulumi);
                v.push(BackendChoice::Crossplane);
                v.push(BackendChoice::Ansible);
                v.push(BackendChoice::Pangea);
                v.push(BackendChoice::Steampipe);
                v.push(BackendChoice::Helm);
                v
            }
            _ => unreachable!(),
        };
        assert_eq!(all_backends.len(), 7);
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Terraform)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Pulumi)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Crossplane)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Ansible)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Pangea)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Steampipe)));
        assert!(all_backends.iter().any(|b| matches!(b, BackendChoice::Helm)));
    }

    #[test]
    fn find_toml_files_nonexistent_dir() {
        let result = find_toml_files(Path::new("/nonexistent"));
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn find_toml_files_empty_dir() {
        let dir = TempDir::new().unwrap();
        let files = find_toml_files(dir.path()).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn find_toml_files_nested() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("test.toml"), "[resource]\nname = \"x\"").unwrap();
        let files = find_toml_files(dir.path()).unwrap();
        assert_eq!(files.len(), 1);
    }

    fn write_minimal_spec(dir: &Path) -> std::path::PathBuf {
        let spec = r#"
openapi: "3.0.0"
info: { title: Test, version: "1.0" }
paths:
  /create-secret:
    post:
      operationId: createSecret
      requestBody:
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/createSecret'
      responses:
        "200": { description: ok }
  /describe-item:
    post:
      operationId: describeItem
      responses:
        "200": { description: ok }
  /delete-item:
    post:
      operationId: deleteItem
      responses:
        "200": { description: ok }
components:
  schemas:
    createSecret:
      type: object
      required: [name, value]
      properties:
        name: { type: string }
        value: { type: string }
    describeItem:
      type: object
      properties:
        name: { type: string }
    deleteItem:
      type: object
      properties:
        name: { type: string }
"#;
        let path = dir.join("spec.yaml");
        fs::write(&path, spec).unwrap();
        path
    }

    fn write_provider_toml(dir: &Path) -> std::path::PathBuf {
        let toml_content = r#"
[provider]
name = "test"
description = "Test provider"
version = "0.1.0"
sdk_import = "github.com/test/sdk"

[auth]
token_field = "token"
env_var = "TEST_TOKEN"
gateway_url_field = "url"
gateway_env_var = "TEST_URL"

[defaults]
skip_fields = ["token"]
"#;
        let path = dir.join("provider.toml");
        fs::write(&path, toml_content).unwrap();
        path
    }

    fn write_resource_toml(dir: &Path) -> std::path::PathBuf {
        let toml_content = r#"
[resource]
name = "test_secret"
description = "Test secret"
category = "secret"

[crud]
create_endpoint = "/create-secret"
create_schema = "createSecret"
read_endpoint = "/describe-item"
read_schema = "describeItem"
delete_endpoint = "/delete-item"
delete_schema = "deleteItem"

[identity]
id_field = "name"
force_new_fields = ["name"]

[fields]
token = { skip = true }
"#;
        let path = dir.join("secret.toml");
        fs::write(&path, toml_content).unwrap();
        path
    }

    #[test]
    fn scaffold_generates_valid_toml() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let output_dir = dir.path().join("scaffold_output");

        let result = super::super::scaffold::run(&spec_path, None, &output_dir);
        // The scaffold command should succeed (may produce 0 files if no CRUD groups match)
        assert!(result.is_ok(), "scaffold failed: {:?}", result.err());

        // If any files were produced, verify they parse as valid TOML
        if output_dir.exists() {
            for entry in glob::glob(&format!("{}/**/*.toml", output_dir.display())).unwrap() {
                let path = entry.unwrap();
                let content = fs::read_to_string(&path).unwrap();
                let parsed: Result<toml::Value, _> = toml::from_str(&content);
                assert!(
                    parsed.is_ok(),
                    "Scaffolded TOML is not valid at {}: {:?}",
                    path.display(),
                    parsed.err()
                );
            }
        }
    }

    #[test]
    fn validate_with_valid_spec() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);

        let result = super::super::validate::run(&spec_path, &resources_dir);
        assert!(result.is_ok(), "validate failed: {:?}", result.err());
    }

    #[test]
    fn validate_with_invalid_spec() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();

        // Write a resource TOML that references a non-existent schema
        let bad_toml = r#"
[resource]
name = "bad_resource"
description = "Bad"
category = "test"

[crud]
create_endpoint = "/create-secret"
create_schema = "NonExistentSchema"
read_endpoint = "/describe-item"
read_schema = "describeItem"
delete_endpoint = "/delete-item"
delete_schema = "deleteItem"

[identity]
id_field = "name"
"#;
        fs::write(resources_dir.join("bad.toml"), bad_toml).unwrap();

        let result = super::super::validate::run(&spec_path, &resources_dir);
        assert!(result.is_err(), "validate should fail with invalid schema reference");
    }

    #[cfg(feature = "terraform")]
    #[test]
    fn generate_terraform_creates_expected_structure() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("output");

        let result = run(
            &BackendChoice::Terraform,
            &spec_path,
            &resources_dir,
            &output_dir,
            Some(&provider_path),
            None,
        );
        assert!(result.is_ok(), "generate failed: {:?}", result.err());

        // Verify expected output files exist
        assert!(
            output_dir.join("provider/provider.go").exists(),
            "provider.go should be generated"
        );
        assert!(
            output_dir.join("resources/helpers.go").exists(),
            "helpers.go should be generated"
        );
        assert!(
            output_dir.join("resources/resource_test_secret.go").exists(),
            "resource Go file should be generated"
        );
        assert!(
            output_dir
                .join("resources/resource_test_secret_test.go")
                .exists(),
            "resource test file should be generated"
        );

        // Verify provider.go references the generated resource
        let provider_code = fs::read_to_string(output_dir.join("provider/provider.go")).unwrap();
        assert!(
            provider_code.contains("NewTestSecretResource") || provider_code.contains("Secret"),
            "provider.go should reference the generated resource type"
        );

        // Verify the resource Go file has CRUD methods
        let resource_code =
            fs::read_to_string(output_dir.join("resources/resource_test_secret.go")).unwrap();
        assert!(
            resource_code.contains("func (r *"),
            "resource Go file should contain methods"
        );
        assert!(
            resource_code.contains("Create"),
            "resource Go file should contain Create method"
        );
        assert!(
            resource_code.contains("Read"),
            "resource Go file should contain Read method"
        );
        assert!(
            resource_code.contains("Delete"),
            "resource Go file should contain Delete method"
        );
    }

    #[test]
    fn scaffold_generates_toml_with_required_sections() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let output_dir = dir.path().join("scaffold_out");

        let result = super::super::scaffold::run(&spec_path, None, &output_dir);
        assert!(result.is_ok(), "scaffold failed: {:?}", result.err());

        // If files were produced, they must have [resource], [crud], [identity] sections
        if output_dir.exists() {
            for entry in glob::glob(&format!("{}/**/*.toml", output_dir.display())).unwrap() {
                let path = entry.unwrap();
                let content = fs::read_to_string(&path).unwrap();
                let parsed: toml::Value = toml::from_str(&content).unwrap();
                assert!(
                    parsed.get("resource").is_some(),
                    "TOML at {} missing [resource] section",
                    path.display()
                );
                assert!(
                    parsed.get("crud").is_some(),
                    "TOML at {} missing [crud] section",
                    path.display()
                );
                assert!(
                    parsed.get("identity").is_some(),
                    "TOML at {} missing [identity] section",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn drift_detects_missing_and_extra_resources() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();

        // Write a resource that does NOT match any spec CRUD group
        let extra_toml = r#"
[resource]
name = "akeyless_custom_thing"
description = "Not in spec"
category = "test"

[crud]
create_endpoint = "/create-secret"
create_schema = "createSecret"
read_endpoint = "/describe-item"
read_schema = "describeItem"
delete_endpoint = "/delete-item"
delete_schema = "deleteItem"

[identity]
id_field = "name"
"#;
        fs::write(resources_dir.join("custom.toml"), extra_toml).unwrap();

        // drift should succeed (it just reports, doesn't error)
        let result = super::super::drift::run(&spec_path, &resources_dir);
        assert!(result.is_ok(), "drift failed: {:?}", result.err());
    }

    #[test]
    fn diff_detects_added_and_removed_endpoints() {
        let dir = TempDir::new().unwrap();

        // Old spec with 3 endpoints
        let old_spec = r#"
openapi: "3.0.0"
info: { title: Old, version: "1.0" }
paths:
  /create-secret:
    post:
      operationId: createSecret
      responses:
        "200": { description: ok }
  /delete-item:
    post:
      operationId: deleteItem
      responses:
        "200": { description: ok }
  /old-endpoint:
    post:
      operationId: oldEndpoint
      responses:
        "200": { description: ok }
components:
  schemas: {}
"#;
        let old_path = dir.path().join("old.yaml");
        fs::write(&old_path, old_spec).unwrap();

        // New spec: /old-endpoint removed, /new-endpoint added
        let new_spec = r#"
openapi: "3.0.0"
info: { title: New, version: "2.0" }
paths:
  /create-secret:
    post:
      operationId: createSecret
      responses:
        "200": { description: ok }
  /delete-item:
    post:
      operationId: deleteItem
      responses:
        "200": { description: ok }
  /new-endpoint:
    post:
      operationId: newEndpoint
      responses:
        "200": { description: ok }
components:
  schemas: {}
"#;
        let new_path = dir.path().join("new.yaml");
        fs::write(&new_path, new_spec).unwrap();

        let result = super::super::diff::run(&old_path, &new_path);
        assert!(result.is_ok(), "diff failed: {:?}", result.err());
    }

    fn noop_render(backend: &BackendChoice, spec_text: &str) -> Vec<(PathBuf, String)> {
        let dir = TempDir::new().unwrap();
        let spec_path = dir.path().join("spec.yaml");
        fs::write(&spec_path, spec_text).unwrap();
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        fs::write(resources_dir.join("widget.toml"), iac_forge::testing::noop::RESOURCE_TOML).unwrap();
        let output_dir = dir.path().join("out");
        let result = run(backend, &spec_path, &resources_dir, &output_dir, Some(&provider_path), None);
        assert!(result.is_ok(), "{backend} generate failed: {:?}", result.err());
        glob::glob(&format!("{}/**/*", output_dir.display()))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|p| p.is_file())
            .filter_map(|p| fs::read_to_string(&p).ok().map(|c| (p, c)))
            .collect()
    }

    fn noop_backends() -> Vec<BackendChoice> {
        vec![
            #[cfg(feature = "terraform")]
            BackendChoice::Terraform,
            #[cfg(feature = "crossplane")]
            BackendChoice::Crossplane,
            #[cfg(feature = "ansible")]
            BackendChoice::Ansible,
            #[cfg(feature = "steampipe")]
            BackendChoice::Steampipe,
            #[cfg(feature = "helm")]
            BackendChoice::Helm,
        ]
    }

    #[test]
    fn noop_marker_reaches_every_backend_through_generate() {
        let note = iac_forge::testing::noop::NOTE;
        for backend in noop_backends() {
            let carried = noop_render(&backend, &iac_forge::testing::noop::carried_spec_text());
            assert!(
                carried.iter().any(|(_, c)| c.contains(note)),
                "{backend}: no file carries the deprecation note"
            );
            let old = noop_render(&backend, &iac_forge::testing::noop::old_spec_text());
            assert!(
                old.iter().all(|(_, c)| !c.contains(note)),
                "{backend}: a spec without removals renders a deprecation"
            );
        }
    }

    #[cfg(feature = "terraform")]
    #[test]
    fn noop_marker_terraform_generate_keeps_deprecates_and_never_sends() {
        let resource = |files: &[(PathBuf, String)]| {
            files
                .iter()
                .find(|(p, _)| p.ends_with("resources/resource_acme_widget.go"))
                .map(|(_, c)| c.clone())
                .expect("resource_acme_widget.go")
        };
        let carried = resource(&noop_render(
            &BackendChoice::Terraform,
            &iac_forge::testing::noop::carried_spec_text(),
        ));
        assert!(carried.contains("\"legacy_mode\": schema.StringAttribute{"));
        assert!(carried.contains(&format!(
            "DeprecationMessage: \"{}\",",
            iac_forge::testing::noop::message()
        )));
        assert!(!carried.contains("body.SetLegacyMode("));
        assert!(!carried.contains(iac_forge::testing::noop::NOOP_READ_PATH));
        let old = resource(&noop_render(
            &BackendChoice::Terraform,
            &iac_forge::testing::noop::old_spec_text(),
        ));
        assert!(!old.contains("DeprecationMessage"));
        assert!(old.contains("body.SetLegacyMode("));
    }

    #[test]
    fn generate_with_pulumi_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("pulumi_output");

        #[cfg(feature = "pulumi")]
        {
            let result = run(
                &BackendChoice::Pulumi,
                &spec_path,
                &resources_dir,
                &output_dir,
                Some(&provider_path),
                None,
            );
            assert!(result.is_ok(), "pulumi generate failed: {:?}", result.err());
            assert!(
                output_dir.join("schema.json").exists(),
                "schema.json should be generated"
            );
            let schema_content = fs::read_to_string(output_dir.join("schema.json")).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&schema_content).unwrap();
            assert_eq!(parsed["name"], "test");
        }
        #[cfg(not(feature = "pulumi"))]
        {
            let _ = (spec_path, provider_path, resources_dir, output_dir);
        }
    }

    #[test]
    fn generate_with_crossplane_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("crossplane_output");

        #[cfg(feature = "crossplane")]
        {
            let result = run(
                &BackendChoice::Crossplane,
                &spec_path,
                &resources_dir,
                &output_dir,
                Some(&provider_path),
                None,
            );
            assert!(result.is_ok(), "crossplane generate failed: {:?}", result.err());
            // Should produce CRD YAML files
            let yamls: Vec<_> = glob::glob(&format!("{}/**/*.yaml", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!yamls.is_empty(), "crossplane should produce YAML files");
        }
        #[cfg(not(feature = "crossplane"))]
        {
            let _ = (spec_path, provider_path, resources_dir, output_dir);
        }
    }

    #[test]
    fn generate_with_ansible_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("ansible_output");

        #[cfg(feature = "ansible")]
        {
            let result = run(
                &BackendChoice::Ansible,
                &spec_path,
                &resources_dir,
                &output_dir,
                Some(&provider_path),
                None,
            );
            assert!(result.is_ok(), "ansible generate failed: {:?}", result.err());
            // Should produce Python module files
            let pyfiles: Vec<_> = glob::glob(&format!("{}/**/*.py", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!pyfiles.is_empty(), "ansible should produce .py files");
        }
        #[cfg(not(feature = "ansible"))]
        {
            let _ = (spec_path, provider_path, resources_dir, output_dir);
        }
    }

    #[test]
    fn generate_with_steampipe_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("steampipe_output");

        #[cfg(feature = "steampipe")]
        {
            let result = run(
                &BackendChoice::Steampipe,
                &spec_path,
                &resources_dir,
                &output_dir,
                Some(&provider_path),
                None,
            );
            assert!(result.is_ok(), "steampipe generate failed: {:?}", result.err());
            // Should produce Go table files and plugin.go
            let gofiles: Vec<_> = glob::glob(&format!("{}/**/*.go", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!gofiles.is_empty(), "steampipe should produce .go files");
            assert!(
                gofiles.iter().any(|f| f.file_name().unwrap() == "plugin.go"),
                "steampipe should produce plugin.go"
            );
        }
        #[cfg(not(feature = "steampipe"))]
        {
            let _ = (spec_path, provider_path, resources_dir, output_dir);
        }
    }

    #[test]
    fn generate_with_helm_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("helm_output");

        #[cfg(feature = "helm")]
        {
            let result = run(
                &BackendChoice::Helm,
                &spec_path,
                &resources_dir,
                &output_dir,
                Some(&provider_path),
                None,
            );
            assert!(result.is_ok(), "helm generate failed: {:?}", result.err());
            // Should produce Chart.yaml files
            let charts: Vec<_> = glob::glob(&format!("{}/**/Chart.yaml", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!charts.is_empty(), "helm should produce Chart.yaml files");

            // Should produce values.yaml files
            let values: Vec<_> = glob::glob(&format!("{}/**/values.yaml", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!values.is_empty(), "helm should produce values.yaml files");

            // Should produce values.schema.json files
            let schemas: Vec<_> = glob::glob(&format!("{}/**/values.schema.json", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(!schemas.is_empty(), "helm should produce values.schema.json files");

            // Templates directory should exist with delegate files
            let templates: Vec<_> = glob::glob(&format!("{}/**/templates/*.yaml", output_dir.display()))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(templates.len() >= 8, "helm should produce at least 8 template files");
        }
        #[cfg(not(feature = "helm"))]
        {
            let _ = (spec_path, provider_path, resources_dir, output_dir);
        }
    }

    #[test]
    #[cfg(all(
        feature = "terraform",
        feature = "pulumi",
        feature = "crossplane",
        feature = "ansible",
        feature = "steampipe",
        feature = "helm"
    ))]
    fn generate_all_creates_subdirectories_per_backend() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("all_output");

        let result = run(
            &BackendChoice::All,
            &spec_path,
            &resources_dir,
            &output_dir,
            Some(&provider_path),
            None,
        );
        assert!(result.is_ok(), "generate all failed: {:?}", result.err());

        assert!(output_dir.join("terraform").exists());
        assert!(output_dir.join("pulumi").exists());
        assert!(output_dir.join("crossplane").exists());
        assert!(output_dir.join("ansible").exists());
        assert!(output_dir.join("steampipe").exists());
        assert!(output_dir.join("helm").exists());
    }

    #[test]
    fn find_toml_files_ignores_non_toml() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("readme.md"), "# readme").unwrap();
        fs::write(dir.path().join("data.json"), "{}").unwrap();
        fs::write(dir.path().join("config.yaml"), "key: value").unwrap();
        fs::write(dir.path().join("actual.toml"), "[section]").unwrap();
        let files = find_toml_files(dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].extension().unwrap() == "toml");
    }

    #[test]
    fn find_toml_files_returns_sorted() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("z_last.toml"), "[a]").unwrap();
        fs::write(dir.path().join("a_first.toml"), "[b]").unwrap();
        fs::write(dir.path().join("m_middle.toml"), "[c]").unwrap();
        let files = find_toml_files(dir.path()).unwrap();
        assert_eq!(files.len(), 3);
        let names: Vec<_> = files.iter().map(|f| f.file_name().unwrap().to_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["a_first.toml", "m_middle.toml", "z_last.toml"]);
    }

    #[test]
    fn find_toml_files_deeply_nested() {
        let dir = TempDir::new().unwrap();
        let deep = dir.path().join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deep.toml"), "[x]").unwrap();
        fs::write(dir.path().join("top.toml"), "[y]").unwrap();
        let files = find_toml_files(dir.path()).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn backend_choice_from_str_roundtrip() {
        use crate::BackendChoice;
        let names = ["terraform", "pulumi", "crossplane", "ansible", "pangea", "steampipe", "helm", "all"];
        for name in &names {
            let parsed: BackendChoice = name.parse().unwrap();
            assert_eq!(parsed.to_string(), *name);
        }
    }

    #[test]
    fn generate_provider_auto_discovery_in_parent() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let output_dir = dir.path().join("output");

        #[cfg(feature = "terraform")]
        {
            let result = run(
                &BackendChoice::Terraform,
                &spec_path,
                &resources_dir,
                &output_dir,
                None,
                None,
            );
            assert!(result.is_ok(), "auto-discovered provider.toml should work: {:?}", result.err());
        }
        #[cfg(not(feature = "terraform"))]
        {
            let _ = (spec_path, resources_dir, output_dir);
        }
    }

    #[test]
    fn generate_missing_provider_toml_errors() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        let output_dir = dir.path().join("output");

        // No provider.toml exists and --provider is not provided
        let result = run(
            &BackendChoice::Terraform,
            &spec_path,
            &resources_dir,
            &output_dir,
            None,
            None,
        );
        assert!(result.is_err(), "should fail when provider.toml is missing");
    }

    #[cfg(feature = "terraform")]
    #[test]
    fn generate_terraform_skips_invalid_resources() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();

        // Write one valid and one invalid resource
        write_resource_toml(&resources_dir);
        let bad_toml = r#"
[resource]
name = "bad_resource"
description = "Bad"
category = "test"

[crud]
create_endpoint = "/nonexistent"
create_schema = "NonExistentSchema"
read_endpoint = "/describe-item"
read_schema = "describeItem"
delete_endpoint = "/delete-item"
delete_schema = "deleteItem"

[identity]
id_field = "name"
"#;
        fs::write(resources_dir.join("bad.toml"), bad_toml).unwrap();

        let output_dir = dir.path().join("output");
        let result = run(
            &BackendChoice::Terraform,
            &spec_path,
            &resources_dir,
            &output_dir,
            Some(&provider_path),
            None,
        );
        // Should succeed even with one invalid resource (it gets skipped)
        assert!(result.is_ok(), "generate should succeed with partial resources: {:?}", result.err());

        // The valid resource should still be generated
        assert!(
            output_dir.join("resources/resource_test_secret.go").exists(),
            "valid resource should still be generated"
        );
    }

    #[test]
    fn generate_terraform_skips_action_specs() {
        let dir = TempDir::new().unwrap();
        let spec_path = write_minimal_spec(dir.path());
        let provider_path = write_provider_toml(dir.path());
        let resources_dir = dir.path().join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        let action = "[resource]\nname = \"test_action\"\ndescription = \"A\"\ncategory = \"test\"\nkind = \"action\"\n\n[action]\nendpoint = \"/create-secret\"\nschema = \"createSecret\"\n";
        fs::write(resources_dir.join("action.toml"), action).unwrap();
        let output_dir = dir.path().join("output");
        let result = run(&BackendChoice::Terraform, &spec_path, &resources_dir, &output_dir, Some(&provider_path), None);
        assert!(result.is_ok(), "an action spec must not fail terraform: {:?}", result.err());
        assert!(output_dir.join("resources/resource_test_secret.go").exists());
    }

    fn locked_fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let spec_path = write_minimal_spec(dir);
        let provider_path = write_provider_toml(dir);
        let resources_dir = dir.join("resources");
        fs::create_dir_all(&resources_dir).unwrap();
        write_resource_toml(&resources_dir);
        (spec_path, provider_path, resources_dir, dir.join("out"), dir.join("out/iac-forge.lock"))
    }

    fn inputs<'a>(backend: &'a BackendChoice, spec: &'a Path, res: &'a Path, out: &'a Path, provider: &'a Path) -> Inputs<'a> {
        Inputs {
            backend,
            spec_path: spec,
            resources_dir: res,
            output_dir: out,
            provider_path: Some(provider),
            data_sources_dir: None,
            stamp: true,
            seams: &[],
            quiet: true,
        }
    }

    #[test]
    fn check_is_clean_after_locked_generate_and_render_is_deterministic() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, lock) = locked_fixture(dir.path());
        let b = BackendChoice::Steampipe;
        let i = inputs(&b, &spec, &res, &out, &provider);
        run_locked(&i, Some(&lock)).unwrap();
        let receipt = generation_lock::check(&i, Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 0, "{receipt:?}");
        assert!(receipt.checked > 0);
        let first = fs::read(&lock).unwrap();
        run_locked(&i, Some(&lock)).unwrap();
        assert_eq!(fs::read(&lock).unwrap(), first);
        let parsed: generation_lock::Lock = serde_json::from_slice(&first).unwrap();
        assert_eq!(parsed.generator.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(parsed.rows[0].spec.name, "spec.yaml");
        assert_eq!(parsed.rows[0].ir.len(), 64);
        for (path, _) in &parsed.rows[0].files {
            if path.ends_with(".go") {
                let text = fs::read_to_string(out.join(path)).unwrap();
                assert!(text.starts_with(&format!("// {}", generation_lock::marker())), "{path}");
            }
        }
    }

    #[test]
    fn check_reports_drift_on_a_changed_byte() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, lock) = locked_fixture(dir.path());
        let b = BackendChoice::Steampipe;
        let i = inputs(&b, &spec, &res, &out, &provider);
        run_locked(&i, Some(&lock)).unwrap();
        let parsed: generation_lock::Lock = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
        let victim = parsed.rows[0].files.keys().next().unwrap().clone();
        let mut bytes = fs::read(out.join(&victim)).unwrap();
        bytes.push(b'\n');
        fs::write(out.join(&victim), bytes).unwrap();
        let receipt = generation_lock::check(&i, Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 1);
        assert_eq!(receipt.changed, vec![victim]);
    }

    #[test]
    fn check_reports_missing_lock_and_stale_files() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, lock) = locked_fixture(dir.path());
        let b = BackendChoice::Steampipe;
        let i = inputs(&b, &spec, &res, &out, &provider);
        run_locked(&i, Some(&lock)).unwrap();
        let mut parsed: generation_lock::Lock = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
        parsed.rows[0].files.insert("gone.go".into(), "0".repeat(64));
        fs::write(out.join("gone.go"), "package gone\n").unwrap();
        fs::write(&lock, parsed.to_bytes().unwrap()).unwrap();
        let receipt = generation_lock::check(&i, Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 1);
        assert_eq!(receipt.stale, vec!["gone.go".to_string()]);
        assert_eq!(receipt.lock, "drift");
        run_locked(&i, Some(&lock)).unwrap();
        assert!(!out.join("gone.go").exists(), "generate removes files its previous lock owned");
        fs::remove_file(&lock).unwrap();
        let receipt = generation_lock::check(&i, Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 1);
        assert_eq!(receipt.lock, "missing");
    }

    #[test]
    fn check_reports_error_with_exit_two() {
        let dir = TempDir::new().unwrap();
        let (_, provider, res, out, lock) = locked_fixture(dir.path());
        let missing = dir.path().join("absent.yaml");
        let b = BackendChoice::Steampipe;
        let receipt = generation_lock::check(&inputs(&b, &missing, &res, &out, &provider), Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 2);
        assert!(receipt.error.is_some());
    }

    #[test]
    fn unstamped_generate_is_byte_identical_to_the_old_path() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, _) = locked_fixture(dir.path());
        run(&BackendChoice::Steampipe, &spec, &res, &out, Some(&provider), None).unwrap();
        assert!(!out.join("iac-forge.lock").exists());
        let b = BackendChoice::Steampipe;
        let mut i = inputs(&b, &spec, &res, &out, &provider);
        i.stamp = false;
        let rendered = render(&i).unwrap();
        for (rel, bytes) in &rendered.files {
            assert_eq!(&fs::read(out.join(rel)).unwrap(), bytes);
            assert!(!String::from_utf8_lossy(bytes).contains("Code generated by iac-forge"));
        }
    }

    #[test]
    fn a_seam_is_never_written_nor_compared_and_is_named_in_the_lock() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, lock) = locked_fixture(dir.path());
        let b = BackendChoice::Steampipe;
        let plain = render(&inputs(&b, &spec, &res, &out, &provider)).unwrap();
        let seam = plain.files.keys().next().unwrap().clone();
        let seams = vec![seam.clone()];
        let mut i = inputs(&b, &spec, &res, &out, &provider);
        i.seams = &seams;
        fs::create_dir_all(out.join(seam.parent().unwrap_or(Path::new("")))).unwrap();
        fs::write(out.join(&seam), "hand owned\n").unwrap();
        run_locked(&i, Some(&lock)).unwrap();
        assert_eq!(fs::read_to_string(out.join(&seam)).unwrap(), "hand owned\n");
        let receipt = generation_lock::check(&i, Some(&lock));
        assert_eq!(receipt.outcome.exit_code(), 0, "{receipt:?}");
        let parsed: generation_lock::Lock = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
        assert_eq!(parsed.rows[0].seams, vec![seam.to_string_lossy().into_owned()]);
        assert!(!parsed.rows[0].files.contains_key(&seam.to_string_lossy().into_owned()));
    }

    #[test]
    fn a_path_that_becomes_a_seam_is_kept_on_disk() {
        let dir = TempDir::new().unwrap();
        let (spec, provider, res, out, lock) = locked_fixture(dir.path());
        let b = BackendChoice::Steampipe;
        run_locked(&inputs(&b, &spec, &res, &out, &provider), Some(&lock)).unwrap();
        let parsed: generation_lock::Lock = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
        let seam = PathBuf::from(parsed.rows[0].files.keys().next().unwrap());
        fs::write(out.join(&seam), "hand owned\n").unwrap();
        let seams = vec![seam.clone()];
        let mut i = inputs(&b, &spec, &res, &out, &provider);
        i.seams = &seams;
        assert_eq!(generation_lock::check(&i, Some(&lock)).stale, Vec::<String>::new());
        run_locked(&i, Some(&lock)).unwrap();
        assert_eq!(fs::read_to_string(out.join(&seam)).unwrap(), "hand owned\n");
        assert_eq!(generation_lock::check(&i, Some(&lock)).outcome.exit_code(), 0);
    }
}
