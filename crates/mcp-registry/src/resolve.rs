//! Launch-configuration and template-variable resolution for MCP Registry servers.

use std::collections::BTreeMap;

use crate::error::Error;
use crate::models::{
    Argument, Input, InputFormat, InputWithVariables, LocalTransport, Package, RemoteTransport,
    RemoteTransportKind, ServerDetail,
};

/// Category of user-configurable field discovered on a registry package or remote endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFieldKind {
    EnvVar,
    Header,
    UrlVariable,
    Argument,
}

/// A single user-configurable field required or optional for launching a registry server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigField {
    /// Lookup key passed in [`ResolveValues`].
    pub key: String,
    pub kind: ConfigFieldKind,
    /// Human-readable label for forms/prompts.
    pub label: String,
    pub description: Option<String>,
    pub is_required: bool,
    pub is_secret: bool,
    pub format: InputFormat,
    pub default: Option<String>,
    pub placeholder: Option<String>,
    pub choices: Vec<String>,
}

/// User-supplied values for resolving a [`Package`], [`RemoteTransport`], or [`ServerDetail`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveValues {
    /// Keyed by [`ConfigField::key`] (env var name, header name, variable name, or argument key).
    pub values: BTreeMap<String, String>,
}

impl ResolveValues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(key.into(), value.into());
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

/// Concrete launch configuration produced from a registry server entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedServer {
    /// Local command-line MCP server speaking stdio JSON-RPC.
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Remote HTTP / SSE MCP server endpoint.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        transport: RemoteTransportKind,
    },
}

/// A concrete distribution option available on a [`ServerDetail`].
#[derive(Debug, Clone, Copy)]
pub enum ServerOption<'a> {
    Package(&'a Package),
    Remote(&'a RemoteTransport),
}

impl<'a> ServerOption<'a> {
    /// Short badge label for this option (e.g. `npm`, `pypi`, `oci`, `streamable-http`, `sse`).
    pub fn badge(&self) -> &str {
        match self {
            Self::Package(p) => p.registry_type.as_str(),
            Self::Remote(r) => r.transport_type.as_str(),
        }
    }

    /// Required runtime binary for package-based options (`npx`, `uvx`, `docker`, `dnx`, etc.), if any.
    pub fn required_runtime(&self) -> Option<&str> {
        match self {
            Self::Package(pkg) => package_runtime_binary(pkg),
            Self::Remote(_) => None,
        }
    }
}

/// Select the preferred runnable distribution option for a [`ServerDetail`].
///
/// Prefers runnable local `stdio` packages (`npm`, `pypi`, `oci`/`docker`, `nuget`, or explicit
/// `runtimeHint`) first, then `streamable-http` remotes, then `sse` remotes.
pub fn preferred_option(server: &ServerDetail) -> Option<ServerOption<'_>> {
    // 1. Prefer stdio packages whose runtime we know how to launch
    for pkg in &server.packages {
        if matches!(pkg.transport, LocalTransport::Stdio) && package_runtime_binary(pkg).is_some() {
            return Some(ServerOption::Package(pkg));
        }
    }
    // 2. Prefer streamable-http remotes
    for remote in &server.remotes {
        if matches!(remote.transport_type, RemoteTransportKind::StreamableHttp) {
            return Some(ServerOption::Remote(remote));
        }
    }
    // 3. Fallback to SSE or any other HTTP-like remote
    if let Some(remote) = server.remotes.first() {
        return Some(ServerOption::Remote(remote));
    }
    // 4. Any local package with an HTTP/SSE transport
    for pkg in &server.packages {
        if matches!(
            pkg.transport,
            LocalTransport::StreamableHttp { .. } | LocalTransport::Sse { .. }
        ) {
            return Some(ServerOption::Package(pkg));
        }
    }
    None
}

/// Collect all user-configurable fields (required and optional) for a [`ServerOption`].
pub fn collect_option_fields(option: ServerOption<'_>) -> Vec<ConfigField> {
    match option {
        ServerOption::Package(pkg) => collect_package_fields(pkg),
        ServerOption::Remote(remote) => collect_remote_fields(remote),
    }
}

/// Collect all user-configurable fields for a [`Package`].
pub fn collect_package_fields(pkg: &Package) -> Vec<ConfigField> {
    let mut fields = Vec::new();
    for ev in &pkg.environment_variables {
        push_input_with_vars(
            &ev.name,
            &ev.name,
            ConfigFieldKind::EnvVar,
            &ev.spec,
            &mut fields,
        );
    }
    for (idx, arg) in pkg
        .runtime_arguments
        .iter()
        .chain(pkg.package_arguments.iter())
        .enumerate()
    {
        match arg {
            Argument::Positional(pos) => {
                let key = pos
                    .value_hint
                    .clone()
                    .unwrap_or_else(|| format!("arg_{idx}"));
                let label = pos.value_hint.clone().unwrap_or_else(|| key.clone());
                push_input_with_vars(
                    &key,
                    &label,
                    ConfigFieldKind::Argument,
                    &pos.spec,
                    &mut fields,
                );
            }
            Argument::Named(named) => {
                push_input_with_vars(
                    &named.name,
                    &named.name,
                    ConfigFieldKind::Argument,
                    &named.spec,
                    &mut fields,
                );
            }
        }
    }
    match &pkg.transport {
        LocalTransport::StreamableHttp { headers, .. } | LocalTransport::Sse { headers, .. } => {
            for header in headers {
                push_input_with_vars(
                    &header.name,
                    &header.name,
                    ConfigFieldKind::Header,
                    &header.spec,
                    &mut fields,
                );
            }
        }
        LocalTransport::Stdio | LocalTransport::Unknown => {}
    }
    dedup_fields(fields)
}

/// Collect all user-configurable fields for a [`RemoteTransport`].
pub fn collect_remote_fields(remote: &RemoteTransport) -> Vec<ConfigField> {
    let mut fields = Vec::new();
    for (var_name, var_input) in &remote.variables {
        fields.push(field_from_input(
            var_name,
            var_name,
            ConfigFieldKind::UrlVariable,
            var_input,
        ));
    }
    for header in &remote.headers {
        push_input_with_vars(
            &header.name,
            &header.name,
            ConfigFieldKind::Header,
            &header.spec,
            &mut fields,
        );
    }
    dedup_fields(fields)
}

/// Resolve a [`ServerDetail`] using its preferred option into a launchable [`ResolvedServer`].
pub fn resolve_server(
    server: &ServerDetail,
    values: &ResolveValues,
) -> Result<ResolvedServer, Error> {
    let option = preferred_option(server).ok_or_else(|| {
        Error::UnsupportedTransport(format!(
            "No supported package or remote transport for `{}`",
            server.name
        ))
    })?;
    resolve_option(option, values)
}

/// Resolve a specific [`ServerOption`] into a launchable [`ResolvedServer`].
pub fn resolve_option(
    option: ServerOption<'_>,
    values: &ResolveValues,
) -> Result<ResolvedServer, Error> {
    match option {
        ServerOption::Package(pkg) => resolve_package(pkg, values),
        ServerOption::Remote(remote) => resolve_remote(remote, values),
    }
}

/// Resolve a [`Package`] into a [`ResolvedServer`].
pub fn resolve_package(pkg: &Package, values: &ResolveValues) -> Result<ResolvedServer, Error> {
    let mut missing = Vec::new();

    if let LocalTransport::StreamableHttp { url, headers } = &pkg.transport {
        let resolved_headers = resolve_kv_list(headers, values, &mut missing);
        if !missing.is_empty() {
            return Err(Error::MissingRequiredInputs(missing));
        }
        return Ok(ResolvedServer::Http {
            url: url.clone(),
            headers: resolved_headers,
            transport: RemoteTransportKind::StreamableHttp,
        });
    }
    if let LocalTransport::Sse { url, headers } = &pkg.transport {
        let resolved_headers = resolve_kv_list(headers, values, &mut missing);
        if !missing.is_empty() {
            return Err(Error::MissingRequiredInputs(missing));
        }
        return Ok(ResolvedServer::Http {
            url: url.clone(),
            headers: resolved_headers,
            transport: RemoteTransportKind::Sse,
        });
    }
    if !matches!(pkg.transport, LocalTransport::Stdio) {
        return Err(Error::UnsupportedTransport(format!(
            "Unsupported local transport on package `{}`",
            pkg.identifier
        )));
    }

    let runner = package_runtime_binary(pkg).ok_or_else(|| {
        Error::UnsupportedTransport(format!(
            "Cannot determine runtime command for registryType `{}` (`{}`)",
            pkg.registry_type, pkg.identifier
        ))
    })?;

    let env = resolve_kv_list(&pkg.environment_variables, values, &mut missing);
    let runtime_args = resolve_arguments(&pkg.runtime_arguments, 0, values, &mut missing);
    let package_args = resolve_arguments(
        &pkg.package_arguments,
        pkg.runtime_arguments.len(),
        values,
        &mut missing,
    );

    if !missing.is_empty() {
        return Err(Error::MissingRequiredInputs(missing));
    }

    let mut args = Vec::new();
    match runner {
        "npx" => {
            if !runtime_args.iter().any(|a| a == "-y" || a == "--yes") {
                args.push("-y".to_string());
            }
            args.extend(runtime_args);
            args.push(format_npm_spec(&pkg.identifier, pkg.version.as_deref()));
            args.extend(package_args);
        }
        "uvx" => {
            args.extend(runtime_args);
            args.push(format_pypi_spec(&pkg.identifier, pkg.version.as_deref()));
            args.extend(package_args);
        }
        "docker" => {
            args.push("run".to_string());
            if !runtime_args
                .iter()
                .any(|a| a == "-i" || a == "--interactive")
            {
                args.push("-i".to_string());
            }
            if !runtime_args.iter().any(|a| a == "--rm") {
                args.push("--rm".to_string());
            }
            for key in env.keys() {
                args.push("-e".to_string());
                args.push(key.clone());
            }
            args.extend(runtime_args);
            args.push(format_oci_spec(&pkg.identifier, pkg.version.as_deref()));
            args.extend(package_args);
        }
        "dnx" => {
            args.extend(runtime_args);
            args.push(format_npm_spec(&pkg.identifier, pkg.version.as_deref()));
            if !args.iter().any(|a| a == "--yes" || a == "-y") {
                args.push("--yes".to_string());
            }
            args.extend(package_args);
        }
        _ => {
            args.extend(runtime_args);
            args.push(pkg.identifier.clone());
            args.extend(package_args);
        }
    }

    Ok(ResolvedServer::Stdio {
        command: runner.to_string(),
        args,
        env,
    })
}

/// Resolve a [`RemoteTransport`] into a [`ResolvedServer::Http`].
pub fn resolve_remote(
    remote: &RemoteTransport,
    values: &ResolveValues,
) -> Result<ResolvedServer, Error> {
    let mut missing = Vec::new();
    let url = expand_template_variables(&remote.url, &remote.variables, values, &mut missing);
    let headers = resolve_kv_list(&remote.headers, values, &mut missing);

    if !missing.is_empty() {
        return Err(Error::MissingRequiredInputs(missing));
    }

    Ok(ResolvedServer::Http {
        url,
        headers,
        transport: remote.transport_type.clone(),
    })
}

/// Determine the executable runner name for a [`Package`], if supported.
pub fn package_runtime_binary(pkg: &Package) -> Option<&str> {
    if let Some(hint) = pkg.runtime_hint.as_deref().map(str::trim)
        && !hint.is_empty()
    {
        return Some(match hint {
            "npm" => "npx",
            "uv" => "uvx",
            other => other,
        });
    }
    match pkg.registry_type.to_ascii_lowercase().as_str() {
        "npm" => Some("npx"),
        "pypi" => Some("uvx"),
        "oci" | "docker" => Some("docker"),
        "nuget" => Some("dnx"),
        _ => None,
    }
}

fn format_npm_spec(identifier: &str, version: Option<&str>) -> String {
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(ver) => format!("{identifier}@{ver}"),
        None => identifier.to_string(),
    }
}

fn format_pypi_spec(identifier: &str, version: Option<&str>) -> String {
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(ver) => format!("{identifier}=={ver}"),
        None => identifier.to_string(),
    }
}

fn format_oci_spec(identifier: &str, version: Option<&str>) -> String {
    let already_tagged = identifier.contains("@sha256:")
        || identifier
            .rsplit_once('/')
            .map(|(_, tail)| tail.contains(':'))
            .unwrap_or_else(|| identifier.contains(':'));
    if already_tagged {
        return identifier.to_string();
    }
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(ver) => format!("{identifier}:{ver}"),
        None => identifier.to_string(),
    }
}

fn field_from_input(key: &str, label: &str, kind: ConfigFieldKind, input: &Input) -> ConfigField {
    ConfigField {
        key: key.to_string(),
        kind,
        label: label.to_string(),
        description: input.description.clone(),
        is_required: input.is_required,
        is_secret: input.is_secret,
        format: input.format.clone(),
        default: input.default.clone(),
        placeholder: input.placeholder.clone(),
        choices: input.choices.clone(),
    }
}

fn push_input_with_vars(
    key: &str,
    label: &str,
    kind: ConfigFieldKind,
    spec: &InputWithVariables,
    out: &mut Vec<ConfigField>,
) {
    if !spec.variables.is_empty() {
        for (var_name, var_input) in &spec.variables {
            let mut field = field_from_input(var_name, var_name, kind, var_input);
            // If parent is required and variable didn't explicitly mark required, inherit requiredness.
            if spec.input.is_required && var_input.default.is_none() {
                field.is_required = true;
            }
            out.push(field);
        }
        return;
    }
    // Fixed constant value with no variables does not need user input.
    if spec.input.value.is_some() {
        return;
    }
    out.push(field_from_input(key, label, kind, &spec.input));
}

fn dedup_fields(fields: Vec<ConfigField>) -> Vec<ConfigField> {
    let mut out: Vec<ConfigField> = Vec::with_capacity(fields.len());
    for field in fields {
        if !out.iter().any(|existing| existing.key == field.key) {
            out.push(field);
        }
    }
    out
}

fn expand_template_variables(
    template: &str,
    variables: &BTreeMap<String, Input>,
    values: &ResolveValues,
    missing: &mut Vec<String>,
) -> String {
    let mut out = template.to_string();
    for (var_name, var_input) in variables {
        let placeholder = format!("{{{var_name}}}");
        if !out.contains(&placeholder) {
            continue;
        }
        if let Some(val) = values
            .get(var_name)
            .or(var_input.value.as_deref())
            .or(var_input.default.as_deref())
        {
            out = out.replace(&placeholder, val);
        } else if var_input.is_required {
            push_unique(missing, var_name);
        }
    }
    out
}

fn resolve_input_with_vars(
    key: &str,
    spec: &InputWithVariables,
    values: &ResolveValues,
    missing: &mut Vec<String>,
) -> Option<String> {
    // Direct override on the outer key wins.
    if let Some(direct) = values.get(key) {
        return Some(direct.to_string());
    }
    if let Some(template) = spec.input.value.as_deref() {
        if spec.variables.is_empty() {
            return Some(template.to_string());
        }
        let mut vars = spec.variables.clone();
        if spec.input.is_required {
            for v in vars.values_mut() {
                if v.default.is_none() {
                    v.is_required = true;
                }
            }
        }
        let before_missing = missing.len();
        let expanded = expand_template_variables(template, &vars, values, missing);
        if missing.len() > before_missing {
            return None;
        }
        return Some(expanded);
    }
    if let Some(default) = spec.input.default.as_deref() {
        return Some(default.to_string());
    }
    if spec.input.is_required {
        push_unique(missing, key);
    }
    None
}

fn resolve_kv_list(
    items: &[crate::models::KeyValueInput],
    values: &ResolveValues,
    missing: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for item in items {
        if let Some(resolved) = resolve_input_with_vars(&item.name, &item.spec, values, missing) {
            out.insert(item.name.clone(), resolved);
        }
    }
    out
}

/// `first_index` continues the numbering of [`collect_package_fields`], which counts runtime
/// and package arguments together.
fn resolve_arguments(
    args: &[Argument],
    first_index: usize,
    values: &ResolveValues,
    missing: &mut Vec<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (idx, arg) in args.iter().enumerate() {
        match arg {
            Argument::Positional(pos) => {
                let key = pos
                    .value_hint
                    .clone()
                    .unwrap_or_else(|| format!("arg_{}", first_index + idx));
                if let Some(val) = resolve_input_with_vars(&key, &pos.spec, values, missing) {
                    out.push(val);
                }
            }
            Argument::Named(named) => {
                if let Some(val) =
                    resolve_input_with_vars(&named.name, &named.spec, values, missing)
                {
                    if named.spec.input.format == InputFormat::Boolean {
                        if val.eq_ignore_ascii_case("true") || val == "1" {
                            out.push(named.name.clone());
                        }
                    } else {
                        out.push(named.name.clone());
                        out.push(val);
                    }
                }
            }
        }
    }
    out
}

fn push_unique(vec: &mut Vec<String>, value: &str) {
    if !vec.iter().any(|existing| existing == value) {
        vec.push(value.to_string());
    }
}
