use std::time::Duration;
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use bollard_buildkit_proto::moby::{
    buildkit::{
        secrets::v1::secrets_server::SecretsServer,
        v1::{
            control_client::ControlClient, CacheOptions, Exporter, SolveRequest, SolveResponse,
            StatusRequest, StatusResponse,
        },
    },
    filesync::{
        packet::file_send_server::FileSendServer as FileSendPacketServer,
        v1::{
            auth_server::AuthServer, file_send_server::FileSendServer,
            file_sync_server::FileSyncServer,
        },
    },
    sshforward::v1::ssh_server::SshServer,
    upload::v1::upload_server::UploadServer,
};
use futures_util::{future::FusedFuture, FutureExt, StreamExt, TryFutureExt};
use log::{debug, warn};
use prost::Message;
use tokio::sync::oneshot;
// use tonic::service::Interceptor;
use tonic::{
    codegen::InterceptedService, metadata::MetadataValue, service::Interceptor, transport::Channel,
};

use crate::{
    auth::DockerCredentials,
    grpc::{
        build::{ImageBuildFrontendOptionsIngest, SecretSource},
        BuildRef, FileTransferLimits,
    },
};

use super::{
    build::{ImageBuildFrontendOptions, ImageBuildLoadInput},
    error::GrpcError,
    export::ImageExporterRequest,
    registry::ImageRegistryOutput,
    GrpcServer,
};

/// DEFAULT_MAX_SEND_MSG_SIZE defines the default maximum message size for
/// sending protobufs passed over the GRPC API.
/// See https://github.com/containerd/containerd/blob/997f813b5cfdd7e120ee60d93b83ac6babbcfb1a/defaults/defaults.go#L23-L25
/// Used by buildkit [here](https://github.com/moby/buildkit/blob/082e8d8cf3267ddd3a28de1e258eaec20ebe3bbe/cmd/buildkitd/main.go#L310)
pub(crate) const DEFAULT_MAX_SEND_MSG_SIZE: usize = 16 << 20;
/// DEFAULT_MAX_RECV_MSG_SIZE defines the default maximum message size for
/// receiving protobufs passed over the GRPC API.
/// See https://github.com/containerd/containerd/blob/997f813b5cfdd7e120ee60d93b83ac6babbcfb1a/defaults/defaults.go#L20-L22
/// Used by buildkit [here](https://github.com/moby/buildkit/blob/082e8d8cf3267ddd3a28de1e258eaec20ebe3bbe/cmd/buildkitd/main.go#L309)
pub(crate) const DEFAULT_MAX_RECV_MSG_SIZE: usize = 16 << 20;
const TEAR_DOWN_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_DEFINITION_SOLVE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The Buildkit Daemon driver opens a GRPC connection by connecting to a Buildkit Daemon over a TCP connection.
pub mod buildkitd;
/// The Buildkit Channel driver opens a GRPC connection by using an existing [`tonic::transport::Channel`]
pub mod channel;
/// The Docker Container driver opens a GRPC connection by instantiating a Buildkit container over
/// the traditional docker socket, and communicating over a docker execution Stdin/Stdout pipe.
pub mod docker_container;
mod gateway;
/// The Moby driver opens a bi-directional GRPC connection by upgrading HTTP `/session` and `/grpc`
/// endpoints over the traditional docker socket.
pub mod moby;

#[derive(Clone, Copy)]
pub(crate) enum SessionMode {
    Direct,
    Cancellable,
}

pub(crate) trait Driver {
    async fn grpc_handle(
        &self,
        session_id: &str,
        services: Vec<GrpcServer>,
    ) -> Result<GrpcHandle, GrpcError>;
    fn begin_solve(&self) -> Result<Box<dyn DriverTearDownHandler>, GrpcError>;
}

pub(crate) struct GrpcHandle {
    pub(crate) control_client: ControlClient<InterceptedService<Channel, DriverInterceptor>>,
    session_bridge: Option<SessionBridge>,
    channel: Channel,
    interceptor: DriverInterceptor,
}

impl GrpcHandle {
    pub(crate) fn new(channel: Channel, interceptor: DriverInterceptor) -> Self {
        Self {
            control_client: ControlClient::with_interceptor(channel.clone(), interceptor.clone()),
            session_bridge: None,
            channel,
            interceptor,
        }
    }

    fn gateway_client(
        &self,
        build_ref: &BuildRef,
    ) -> bollard_buildkit_proto::moby::buildkit::v1::frontend::llb_bridge_client::LlbBridgeClient<
        InterceptedService<Channel, DriverInterceptor>,
    >{
        let mut interceptor = self.interceptor.clone();
        interceptor.build_ref = Some(build_ref.as_ref().to_string());
        bollard_buildkit_proto::moby::buildkit::v1::frontend::llb_bridge_client::LlbBridgeClient::with_interceptor(
            self.channel.clone(),
            interceptor,
        )
    }
}

mod private {
    pub trait SolveDefinitionSealed {}
}

/// Cleans up driver resources created for a solve.
///
/// Implementations must be idempotent: when a solve future is cancelled while
/// teardown is in flight, the guard retries teardown once from a fresh
/// runtime, so `tear_down` may observe partially torn-down state or run more
/// than once for the same solve.
pub(crate) trait DriverTearDownHandler: Send + Sync {
    fn tear_down(
        &self,
    ) -> std::pin::Pin<Box<dyn futures_core::Future<Output = Result<(), GrpcError>> + Send + 'static>>;
}

struct TearDownGuard {
    handler: Arc<dyn DriverTearDownHandler>,
    timeout: Duration,
    armed: bool,
    completed: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DriverInterceptor {
    session_id: String,
    metadata_grpc_method: Vec<String>,
    build_ref: Option<String>,
}

/// Parameterises the [`docker_container::DockerContainer`] or [`moby::Moby`] driver with an exporter configuration. See
/// <https://docs.docker.com/build/exporters/oci-docker/>
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ImageExporterEnum {
    /// Export using the `oci` exporter.
    OCI(ImageExporterRequest),
    /// Export using the `docker` exporter.
    Docker(ImageExporterRequest),
}

/// Exporter selection for a direct LLB definition solve.
///
/// Image exporters either write a Docker or OCI archive to the destination
/// supplied when constructing their [`ImageExporterRequest`]. For configured
/// images stored directly in Docker Engine, use [`moby::Moby::build_image`].
#[derive(Clone)]
#[non_exhaustive]
pub enum DefinitionExporter {
    /// Export the solved filesystem into a local directory.
    Local(PathBuf),
    /// Export a Docker image archive.
    Docker(ImageExporterRequest),
    /// Export an OCI image archive.
    OCI(ImageExporterRequest),
}

/// A direct Moby image-store build from an LLB definition.
#[derive(Clone)]
pub struct MobyImageBuildRequest {
    /// The pre-built LLB definition to solve.
    pub(crate) definition: bollard_buildkit_proto::pb::Definition,
    /// OCI/Docker image runtime configuration returned to BuildKit.
    pub(crate) image_config: serde_json::Value,
    /// The single target platform for this image.
    pub(crate) platform: super::build::ImageBuildPlatform,
    /// Image reference to store in Docker Engine (for example `example/app:dev`).
    pub(crate) tag: String,
    /// Existing direct-solve options such as caches, credentials, secrets and timeout.
    pub(crate) options: DefinitionSolveOptions,
}

impl MobyImageBuildRequest {
    /// Construct a Moby direct image build request.
    pub fn new(
        definition: bollard_buildkit_proto::pb::Definition,
        image_config: serde_json::Value,
        platform: super::build::ImageBuildPlatform,
        tag: impl Into<String>,
    ) -> Self {
        Self {
            definition,
            image_config,
            platform,
            tag: tag.into(),
            options: DefinitionSolveOptions::default(),
        }
    }

    /// Set existing direct-solve options for this build.
    pub fn with_options(mut self, options: DefinitionSolveOptions) -> Self {
        self.options = options;
        self
    }
}

impl fmt::Debug for MobyImageBuildRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MobyImageBuildRequest")
            .field("definition_ops", &self.definition.def.len())
            .field("platform", &self.platform)
            .field("tag", &self.tag)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct LocalMount {
    pub(crate) root: Arc<cap_std::fs::Dir>,
    pub(crate) path: PathBuf,
}

/// Builder for direct LLB definition solve options.
#[derive(Debug, Clone, Default)]
pub struct DefinitionSolveOptionsBuilder {
    options: DefinitionSolveOptions,
}

/// A direct-definition solve request.
///
/// Direct solves inspect every operation in `definition`. This includes
/// operations that the final wrapper does not use. Every operation must contain
/// valid protobuf data. A `local://` source must not set `local.session`. A
/// required SSH mount must use a registered agent. Do not add unused operations
/// that break these rules.
#[derive(Clone)]
pub struct DefinitionSolveRequest {
    /// The pre-built LLB definition to solve.
    pub(crate) definition: bollard_buildkit_proto::pb::Definition,
    /// Where to export the result.
    pub(crate) exporter: DefinitionExporter,
    options: DefinitionSolveOptions,
    build_ref: Option<BuildRef>,
}

#[derive(Debug, PartialEq, Eq)]
struct SolveRequestSummary {
    has_ref: bool,
    has_session: bool,
    has_definition: bool,
    definition_ops: usize,
    frontend_attrs: usize,
    frontend_inputs: usize,
    entitlements: usize,
    exporters: usize,
    cache_exports: usize,
    cache_imports: usize,
    has_source_policy: bool,
    has_source_policy_session: bool,
    internal: bool,
    enable_session_exporter: bool,
}

impl TearDownGuard {
    fn new(handler: Box<dyn DriverTearDownHandler>) -> Self {
        Self::with_timeout(handler, TEAR_DOWN_TIMEOUT)
    }

    fn with_timeout(handler: Box<dyn DriverTearDownHandler>, timeout: Duration) -> Self {
        Self {
            handler: Arc::from(handler),
            timeout,
            armed: true,
            completed: false,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn tear_down(&mut self) -> Result<(), GrpcError> {
        if self.completed {
            return Err(GrpcError::TearDownTaskUnavailable);
        }
        let result = run_tear_down(Arc::clone(&self.handler), self.timeout).await;
        self.completed = true;
        result
    }
}

async fn run_tear_down(
    handler: Arc<dyn DriverTearDownHandler>,
    timeout: Duration,
) -> Result<(), GrpcError> {
    match tokio::time::timeout(timeout, handler.tear_down()).await {
        Ok(result) => result,
        Err(_) => Err(GrpcError::from(tonic::Status::deadline_exceeded(
            "driver teardown exceeded its timeout",
        ))),
    }
}

impl Drop for TearDownGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        if self.completed {
            return;
        }

        let handler = Arc::clone(&self.handler);
        let timeout = self.timeout;
        let thread = std::thread::Builder::new()
            .name(String::from("bollard-buildkit-teardown"))
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        if let Err(error) = runtime.block_on(run_tear_down(handler, timeout)) {
                            warn!(
                                "failed to tear down BuildKit driver after cancellation: {error}"
                            );
                        }
                    }
                    Err(error) => {
                        warn!("failed to create BuildKit teardown runtime: {error}");
                    }
                }
            });
        if let Err(error) = thread {
            warn!("failed to spawn BuildKit teardown thread: {error}");
        }
    }
}

impl Interceptor for DriverInterceptor {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        let metadata = req.metadata_mut();

        metadata.insert(
            "x-docker-expose-session-uuid",
            self.session_id
                .parse()
                .map_err(|_| tonic::Status::invalid_argument("invalid 'session_id' argument"))?,
        );

        debug!("grpc-method: {:?}", self.metadata_grpc_method.join(","));
        for metadata_grpc_method_value in &self.metadata_grpc_method {
            let metadata_value = metadata_grpc_method_value
                .parse::<MetadataValue<tonic::metadata::Ascii>>()
                .map_err(|_| tonic::Status::invalid_argument("invalid grpc method name"))?;
            metadata.append("x-docker-expose-session-grpc-method", metadata_value);
        }

        if let Some(build_ref) = &self.build_ref {
            metadata.insert(
                "buildkit-controlapi-buildid",
                build_ref
                    .parse()
                    .map_err(|_| tonic::Status::invalid_argument("invalid build reference"))?,
            );
        }

        Ok(req)
    }
}

impl std::fmt::Debug for DefinitionExporter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => formatter.write_str("DefinitionExporter::Local(..)"),
            Self::Docker(_) => formatter.write_str("DefinitionExporter::Docker(..)"),
            Self::OCI(_) => formatter.write_str("DefinitionExporter::OCI(..)"),
        }
    }
}

/// An entitlement explicitly granted to a direct LLB solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Entitlement {
    /// Allow BuildKit operations that request host networking.
    NetworkHost,
    /// Allow BuildKit operations that request insecure security mode.
    SecurityInsecure,
}

impl Entitlement {
    fn as_str(self) -> &'static str {
        match self {
            Self::NetworkHost => "network.host",
            Self::SecurityInsecure => "security.insecure",
        }
    }

    pub(crate) fn daemon_argument(self) -> &'static str {
        match self {
            Self::NetworkHost => "--allow-insecure-entitlement=network.host",
            Self::SecurityInsecure => "--allow-insecure-entitlement=security.insecure",
        }
    }
}

/// The result of solving a direct LLB definition.
#[derive(Clone)]
#[non_exhaustive]
pub struct DefinitionSolveResult {
    build_ref: BuildRef,
    exporter_response: HashMap<String, String>,
}

impl fmt::Debug for DefinitionSolveResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DefinitionSolveResult")
            .field("build_ref", &self.build_ref)
            .field("exporter_response_count", &self.exporter_response.len())
            .finish()
    }
}

impl DefinitionSolveResult {
    /// Return the effective BuildKit build reference used for the solve.
    pub fn build_ref(&self) -> &BuildRef {
        &self.build_ref
    }

    /// Return the complete response emitted by the BuildKit exporter.
    pub fn exporter_response(&self) -> &HashMap<String, String> {
        &self.exporter_response
    }
}

/// Options for a direct LLB definition solve.
#[derive(Clone)]
pub struct DefinitionSolveOptions {
    cache_to: Vec<bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry>,
    cache_from: Vec<bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry>,
    credentials: HashMap<String, DockerCredentials>,
    secrets: HashMap<String, SecretSource>,
    ssh: HashMap<String, super::SshAgentSource>,
    entitlements: BTreeSet<Entitlement>,
    timeout: Option<Duration>,
    file_transfer_limits: FileTransferLimits,
    local_mounts: HashMap<String, LocalMount>,
}

impl std::fmt::Debug for DefinitionSolveOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DefinitionSolveOptions")
            .field("cache_to_count", &self.cache_to.len())
            .field("cache_from_count", &self.cache_from.len())
            .field("credential_count", &self.credentials.len())
            .field("secret_count", &self.secrets.len())
            .field("ssh_agent_count", &self.ssh.len())
            .field("entitlement_count", &self.entitlements.len())
            .field("timeout", &self.timeout)
            .field("file_transfer_limits", &self.file_transfer_limits)
            .field("local_mount_count", &self.local_mounts.len())
            .finish()
    }
}

impl std::fmt::Debug for LocalMount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalMount")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Default for DefinitionSolveOptions {
    fn default() -> Self {
        Self {
            cache_to: Vec::new(),
            cache_from: Vec::new(),
            credentials: HashMap::new(),
            secrets: HashMap::new(),
            ssh: HashMap::new(),
            entitlements: BTreeSet::new(),
            timeout: Some(DEFAULT_DEFINITION_SOLVE_TIMEOUT),
            file_transfer_limits: FileTransferLimits::default(),
            local_mounts: HashMap::new(),
        }
    }
}

impl DefinitionSolveOptionsBuilder {
    /// Construct empty direct-definition solve options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a cache export configuration.
    pub fn cache_to(
        mut self,
        cache: &bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry,
    ) -> Self {
        self.options.cache_to.push(cache.clone());
        self
    }

    /// Add a cache import configuration.
    pub fn cache_from(
        mut self,
        cache: &bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry,
    ) -> Self {
        self.options.cache_from.push(cache.clone());
        self
    }

    /// Configure credentials for a registry host.
    pub fn credential(mut self, host: impl Into<String>, credentials: DockerCredentials) -> Self {
        self.options.credentials.insert(host.into(), credentials);
        self
    }

    /// Expose a secret source under the given BuildKit secret ID.
    pub fn secret(mut self, id: impl Into<String>, source: SecretSource) -> Self {
        self.options.secrets.insert(id.into(), source);
        self
    }

    /// Enable SSH agent forwarding for the solve.
    ///
    /// `true` is exactly equivalent to registering `DefaultAgentSocket` under
    /// the `default` ID. Registering an ID again replaces its previous source;
    /// `false` removes only the `default` entry and leaves named agents intact.
    pub fn enable_ssh(mut self, enable: bool) -> Self {
        if enable {
            return self.set_ssh_agent(None, &super::SshAgentSource::DefaultAgentSocket);
        }
        self.options.ssh.remove(super::DEFAULT_SSH_AGENT_ID);
        self
    }

    /// Register an SSH agent source under a BuildKit SSH mount ID.
    ///
    /// `None` selects BuildKit's implicit `default` ID. An empty ID is also
    /// normalized to `default` to match BuildKit's protocol behavior.
    pub fn set_ssh_agent(mut self, id: Option<&str>, source: &super::SshAgentSource) -> Self {
        let id = id
            .filter(|id| !id.is_empty())
            .unwrap_or(super::DEFAULT_SSH_AGENT_ID);
        self.options.ssh.insert(String::from(id), source.clone());
        self
    }

    /// Explicitly grant an entitlement required by the direct solve.
    pub fn entitlement(mut self, entitlement: Entitlement) -> Self {
        self.options.entitlements.insert(entitlement);
        self
    }

    /// Set one wall-clock deadline for setup and the active solve.
    ///
    /// The default is ten minutes. Teardown has a separate bounded timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.options.timeout = Some(timeout);
        self
    }

    /// Reject a packet export once it reaches this many filesystem entries.
    pub fn max_files(mut self, max_files: u64) -> Self {
        self.options.file_transfer_limits.max_files = Some(max_files);
        self
    }

    /// Reject a packet export once its declared entry sizes exceed this total.
    pub fn max_bytes(mut self, max_bytes: u64) -> Self {
        self.options.file_transfer_limits.max_bytes = Some(max_bytes);
        self
    }

    /// Expose a host directory under a BuildKit `local://` source name.
    ///
    /// On Windows, local-source paths remain subject to the host's long-path
    /// configuration and the underlying filesystem runtime. Enable Windows
    /// long-path support when exposing deeply nested directories.
    pub fn local_mount(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Result<Self, GrpcError> {
        let name = name.into();
        let path = path.into();
        if name.is_empty() {
            return Err(GrpcError::InvalidLocalMount {
                name,
                path,
                reason: String::from("mount name must not be empty"),
            });
        }

        let root = cap_std::fs::Dir::open_ambient_dir(&path, cap_std::ambient_authority())
            .map_err(|error| GrpcError::InvalidLocalMount {
                name: name.clone(),
                path: path.clone(),
                reason: error.to_string(),
            })?;

        self.options.local_mounts.insert(
            name,
            LocalMount {
                root: Arc::new(root),
                path,
            },
        );
        Ok(self)
    }

    /// Consume the builder and return immutable solve options.
    pub fn build(self) -> DefinitionSolveOptions {
        self.options
    }
}

impl fmt::Debug for DefinitionSolveRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let exporter = match &self.exporter {
            DefinitionExporter::Local(_) => "local",
            DefinitionExporter::Docker(_) => "docker",
            DefinitionExporter::OCI(_) => "oci",
        };

        formatter
            .debug_struct("DefinitionSolveRequest")
            .field("definition_ops", &self.definition.def.len())
            .field("exporter", &exporter)
            .field("options", &self.options)
            .field("has_build_ref", &self.build_ref.is_some())
            .finish()
    }
}

impl From<&SolveRequest> for SolveRequestSummary {
    fn from(request: &SolveRequest) -> Self {
        Self {
            has_ref: !request.r#ref.is_empty(),
            has_session: !request.session.is_empty(),
            has_definition: request.definition.is_some(),
            definition_ops: request
                .definition
                .as_ref()
                .map_or(0, |definition| definition.def.len()),
            frontend_attrs: request.frontend_attrs.len(),
            frontend_inputs: request.frontend_inputs.len(),
            entitlements: request.entitlements.len(),
            exporters: request.exporters.len(),
            cache_exports: request
                .cache
                .as_ref()
                .map_or(0, |cache| cache.exports.len()),
            cache_imports: request
                .cache
                .as_ref()
                .map_or(0, |cache| cache.imports.len()),
            has_source_policy: request.source_policy.is_some(),
            has_source_policy_session: !request.source_policy_session.is_empty(),
            internal: request.internal,
            enable_session_exporter: request.enable_session_exporter,
        }
    }
}

impl DefinitionSolveRequest {
    /// Construct a request for a definition and exporter.
    pub fn new(
        definition: bollard_buildkit_proto::pb::Definition,
        exporter: DefinitionExporter,
    ) -> Self {
        Self {
            definition,
            exporter,
            options: DefinitionSolveOptions::default(),
            build_ref: None,
        }
    }

    /// Set immutable solve options.
    pub fn with_options(mut self, options: DefinitionSolveOptions) -> Self {
        self.options = options;
        self
    }

    /// Set the BuildKit build reference.
    pub fn with_build_ref(mut self, build_ref: BuildRef) -> Self {
        self.build_ref = Some(build_ref);
        self
    }

    /// Return the pre-built LLB definition.
    pub fn definition(&self) -> &bollard_buildkit_proto::pb::Definition {
        &self.definition
    }

    /// Return the configured exporter.
    pub fn exporter(&self) -> &DefinitionExporter {
        &self.exporter
    }

    /// Return the configured solve options.
    pub fn options(&self) -> &DefinitionSolveOptions {
        &self.options
    }

    /// Return the optional BuildKit build reference.
    pub fn build_ref(&self) -> Option<&BuildRef> {
        self.build_ref.as_ref()
    }
}

/// Trait for solving a pre-built LLB definition without a frontend.
pub trait SolveDefinition: private::SolveDefinitionSealed {
    /// Solve a direct LLB definition and export its result.
    async fn solve_definition(
        &self,
        request: DefinitionSolveRequest,
    ) -> Result<DefinitionSolveResult, GrpcError>;
}

/// Trait enabling container exports.
pub trait Export {
    /// Export the container to a tar
    async fn export(
        &self,
        exporter_request: ImageExporterEnum,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError>;
}

/// Trait enabling docker builds.
pub trait Build {
    /// Build a docker container without exporting
    async fn docker_build(
        &self,
        name: &str,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError>;
}

/// Trait enabling registry facilities
pub trait Image {
    /// Push a container build to the registry
    async fn registry(
        &self,
        output: ImageRegistryOutput,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError>;
}

#[allow(
    clippy::too_many_arguments,
    reason = "The nature of this function requires many parameters, maybe we can eventually create a Request structure?"
)]
pub(crate) async fn solve(
    driver: &impl Driver,
    exporter: &str,
    exporter_attrs: HashMap<String, String>,
    path: Option<PathBuf>,
    frontend_opts: ImageBuildFrontendOptions,
    load_input: ImageBuildLoadInput,
    credentials: Option<HashMap<&str, DockerCredentials>>,
    build_ref: Option<super::BuildRef>,
) -> Result<(), GrpcError> {
    let (request, services) = prepare_frontend_solve(
        exporter,
        exporter_attrs,
        path,
        frontend_opts,
        load_input,
        credentials,
        build_ref,
    );
    let tear_down_handler = driver.begin_solve()?;
    let session_id = request.session.clone();
    execute_solve(
        driver,
        &session_id,
        request,
        services,
        tear_down_handler,
        None,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn prepare_frontend_solve(
    exporter: &str,
    exporter_attrs: HashMap<String, String>,
    path: Option<PathBuf>,
    frontend_opts: ImageBuildFrontendOptions,
    load_input: ImageBuildLoadInput,
    credentials: Option<HashMap<&str, DockerCredentials>>,
    build_ref: Option<BuildRef>,
) -> (SolveRequest, Vec<GrpcServer>) {
    let session_id = crate::grpc::new_id();

    let ImageBuildLoadInput::Upload(payload) = load_input;

    let mut upload_provider = super::UploadProvider::new();
    let context = upload_provider.add(payload.to_vec());

    let ImageBuildFrontendOptionsIngest {
        cache_to,
        cache_from,
        mut frontend_attrs,
        secret_sources,
        ssh,
    } = frontend_opts.consume();

    frontend_attrs.insert(String::from("context"), context);

    let mut auth_provider = super::AuthProvider::new();
    if let Some(creds) = credentials {
        for (host, docker_credentials) in creds {
            auth_provider.set_docker_credentials(host, docker_credentials);
        }
    }

    let secret_provider = super::SecretProvider::new(secret_sources);

    let auth = AuthServer::new(auth_provider);
    let upload = UploadServer::new(upload_provider)
        .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
        .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);

    let secret = SecretsServer::new(secret_provider)
        .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
        .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);

    let mut services: Vec<GrpcServer> = vec![
        GrpcServer::Auth(auth),
        GrpcServer::Upload(upload),
        GrpcServer::Secrets(secret),
    ];

    if ssh {
        // `ImageBuildFrontendOptions::enable_ssh` is still a plain bool, so
        // the GRPC-driver path keeps exactly its previous behaviour: the one
        // implicit `default` agent, forwarded to the host's `SSH_AUTH_SOCK`.
        // Named agents are exposed on `ImageBuildSessionProviders` only.
        let ssh_provider = super::SshProvider::new(HashMap::from([(
            String::from(super::DEFAULT_SSH_AGENT_ID),
            super::SshAgentSource::DefaultAgentSocket,
        )]));
        let ssh = SshServer::new(ssh_provider)
            .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
            .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);

        services.push(GrpcServer::Ssh(ssh));
    }

    if let Some(path) = path {
        let filesend = FileSendServer::new(super::FileSendImpl::new(path.as_path()))
            .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
            .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);

        services.push(GrpcServer::FileSend(filesend));
    }

    let id = build_ref.unwrap_or_default();

    let solve_request = SolveRequest {
        r#ref: id.into(),
        cache: Some(CacheOptions {
            export_ref_deprecated: String::new(),
            import_refs_deprecated: Vec::new(),
            export_attrs_deprecated: HashMap::new(),
            exports: cache_to,
            imports: cache_from,
        }),
        definition: None,
        entitlements: vec![],
        exporter_deprecated: String::from(exporter),
        exporter_attrs_deprecated: exporter_attrs,
        frontend: String::from("dockerfile.v0"),
        frontend_attrs,
        frontend_inputs: HashMap::new(),
        session: session_id,
        exporters: vec![],
        internal: false,
        source_policy: None,
        enable_session_exporter: false,
        source_policy_session: String::new(),
        compatibility_version: 0,
        proxy_network: false,
    };

    (solve_request, services)
}

const STATUS_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

struct SessionBridge(tokio::task::JoinHandle<std::io::Result<(u64, u64)>>);

impl Drop for SessionBridge {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ProgressCleanup {
    bridge: Option<SessionBridge>,
    handler: Arc<dyn DriverTearDownHandler>,
}

impl ProgressCleanup {
    async fn run(&mut self) -> Result<(), GrpcError> {
        let session_result = Self::close_session(&mut self.bridge).await;
        let teardown_result = run_tear_down(Arc::clone(&self.handler), TEAR_DOWN_TIMEOUT).await;
        session_result.and(teardown_result)
    }

    async fn close_session(bridge: &mut Option<SessionBridge>) -> Result<(), GrpcError> {
        let result = match bridge {
            Some(bridge) => {
                bridge.0.abort();
                match tokio::time::timeout(SESSION_CLOSE_TIMEOUT, &mut bridge.0).await {
                    Ok(Ok(result)) => result.map(|_| ()).map_err(|error| {
                        tonic::Status::unavailable(format!("BuildKit session transport: {error}"))
                    }),
                    Ok(Err(error)) if error.is_cancelled() => Ok(()),
                    Ok(Err(error)) => Err(tonic::Status::internal(format!(
                        "BuildKit session bridge failed: {error}"
                    ))),
                    Err(_) => Err(tonic::Status::deadline_exceeded(
                        "BuildKit session bridge did not close",
                    )),
                }
            }
            None => Ok(()),
        };
        *bridge = None;
        result.map_err(GrpcError::from)
    }
}

#[derive(Default)]
struct ProgressCleanupGuard(Option<ProgressCleanup>);

impl ProgressCleanupGuard {
    fn start_worker(
        fallback: Arc<std::sync::Mutex<Option<ProgressCleanup>>>,
    ) -> (
        oneshot::Receiver<oneshot::Sender<ProgressCleanup>>,
        oneshot::Receiver<Result<(), GrpcError>>,
    ) {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (result_tx, result_rx) = oneshot::channel();
        let worker_fallback = Arc::clone(&fallback);
        let spawn = std::thread::Builder::new()
            .name(String::from("bollard-buildkit-progress-cleanup"))
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(async move {
                        let initial = worker_fallback.lock().unwrap().take();
                        let payload = match initial {
                            Some(payload) => Some(payload),
                            None => {
                                let (send, receive) = oneshot::channel();
                                if ready_tx.send(send).is_err() {
                                    return;
                                }
                                receive.await.ok()
                            }
                        };
                        if let Some(mut cleanup) = payload {
                            let result = cleanup.run().await;
                            if let Err(Err(error)) = result_tx.send(result) {
                                warn!("failed to clean up cancelled BuildKit progress: {error}");
                            }
                        }
                    }),
                    Err(error) => {
                        warn!("failed to create BuildKit cleanup runtime: {error}");
                        Self::fallback(&worker_fallback);
                    }
                }
            });
        if let Err(error) = spawn {
            warn!("failed to start BuildKit cleanup worker: {error}");
            Self::fallback(&fallback);
        }
        (ready_rx, result_rx)
    }

    fn fallback(payload: &std::sync::Mutex<Option<ProgressCleanup>>) {
        if let Some(ProgressCleanup {
            mut bridge,
            handler,
        }) = payload.lock().unwrap().take()
        {
            // Arm the retry before spawning, since shutdown can drop the task unpolled.
            let mut teardown = TearDownGuard {
                handler,
                timeout: TEAR_DOWN_TIMEOUT,
                armed: true,
                completed: false,
            };
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let session_result = ProgressCleanup::close_session(&mut bridge).await;
                    let teardown_result = teardown.tear_down().await;
                    if let Err(error) = session_result.and(teardown_result) {
                        warn!("failed to clean up cancelled BuildKit progress: {error}");
                    }
                });
            } else {
                drop(bridge);
                drop(teardown);
            }
        }
    }

    async fn finish(&mut self) -> Result<(), GrpcError> {
        let (ready, result) = Self::start_worker(Arc::default());
        self.finish_with_worker(ready, result).await
    }

    async fn finish_with_worker(
        &mut self,
        ready: oneshot::Receiver<oneshot::Sender<ProgressCleanup>>,
        result: oneshot::Receiver<Result<(), GrpcError>>,
    ) -> Result<(), GrpcError> {
        if let Ok(send) = ready.await {
            match send.send(self.0.take().expect("cleanup is armed")) {
                Ok(()) => {
                    return result
                        .await
                        .unwrap_or(Err(GrpcError::TearDownTaskUnavailable))
                }
                Err(cleanup) => self.0 = Some(cleanup),
            }
        }
        let result = self.0.as_mut().expect("cleanup is armed").run().await;
        self.0 = None;
        result
    }
}

impl Drop for ProgressCleanupGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            Self::start_worker(Arc::new(std::sync::Mutex::new(Some(cleanup))));
        }
    }
}

fn registry_with_progress<'a, F>(
    driver: &'a (impl Driver + Sync),
    open_session: impl FnOnce(String, Vec<GrpcServer>) -> F + Send + 'a,
    output: ImageRegistryOutput,
    frontend_opts: ImageBuildFrontendOptions,
    load_input: ImageBuildLoadInput,
    credentials: Option<HashMap<&'a str, DockerCredentials>>,
    build_ref: Option<BuildRef>,
) -> impl futures_core::Stream<Item = Result<StatusResponse, GrpcError>> + Send + 'a
where
    F: std::future::Future<Output = Result<GrpcHandle, GrpcError>> + Send + 'a,
{
    async_stream::try_stream! {
        let (request, services) = prepare_frontend_solve(
            "image", output.into_map(), None, frontend_opts, load_input, credentials, build_ref,
        );
        let handler = Arc::from(driver.begin_solve()?);
        let mut cleanup = ProgressCleanupGuard(Some(ProgressCleanup { bridge: None, handler }));
        let operation_result = match open_session(request.session.clone(), services).await {
            Ok(handle) => {
                cleanup.0.as_mut().expect("cleanup is armed").bridge = handle.session_bridge;
                let batches = solve_progress(handle.control_client, request);
                tokio::pin!(batches);
                loop {
                    match batches.next().await {
                        Some(Ok(batch)) => yield batch,
                        Some(Err(error)) => break Err(error),
                        None => break Ok(()),
                    }
                }
            }
            Err(error) => Err(error),
        };
        let cleanup_result = cleanup.finish().await;
        if let (Err(_), Err(error)) = (&operation_result, &cleanup_result) {
            warn!("failed to clean up BuildKit progress after operation failure: {error}");
        }
        operation_result.and(cleanup_result)?;
    }
}

fn solve_progress(
    mut client: ControlClient<InterceptedService<Channel, DriverInterceptor>>,
    request: SolveRequest,
) -> impl futures_core::Stream<Item = Result<StatusResponse, GrpcError>> + Send {
    async_stream::try_stream! {
        client = client
            .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
            .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);
        let mut status_client = client.clone();
        let status_request = StatusRequest { r#ref: request.r#ref.clone() };
        debug!("sending solve request: {:?}", SolveRequestSummary::from(&request));
        let solve = client.solve(request).fuse();
        tokio::pin!(solve);
        let mut status = read_progress(solve.as_mut(), status_client.status(status_request))
            .await?
            .into_inner();
        while let Some(batch) = read_progress(solve.as_mut(), status.message()).await? {
            yield batch;
        }
        if !solve.is_terminated() {
            solve.await?;
        }
    }
}

async fn read_progress<T>(
    mut solve: std::pin::Pin<
        &mut impl FusedFuture<Output = Result<tonic::Response<SolveResponse>, tonic::Status>>,
    >,
    read: impl std::future::Future<Output = Result<T, tonic::Status>>,
) -> Result<T, GrpcError> {
    tokio::pin!(read);
    if !solve.is_terminated() {
        tokio::select! {
            biased;
            result = solve.as_mut() => {
                result?;
                #[cfg(test)]
                let _ = tests::POST_SOLVE_DRAIN.try_with(|drain| drain.notify_one());
            }
            result = &mut read => return Ok(result?),
        }
    }
    Ok(tokio::time::timeout(STATUS_DRAIN_TIMEOUT, read)
        .await
        .map_err(|_| {
            tonic::Status::deadline_exceeded("BuildKit progress status stalled after solve")
        })??)
}

pub(crate) async fn solve_definition(
    driver: &impl Driver,
    request: DefinitionSolveRequest,
) -> Result<DefinitionSolveResult, GrpcError> {
    let session_id = crate::grpc::new_id();
    let deadline = request
        .options
        .timeout
        .map(|timeout| {
            Instant::now().checked_add(timeout).ok_or_else(|| {
                GrpcError::from(tonic::Status::invalid_argument(
                    "direct solve timeout is too large",
                ))
            })
        })
        .transpose()?;

    let DefinitionSolveRequest {
        definition,
        exporter,
        options,
        build_ref,
    } = request;

    validate_definition(&definition, &options.ssh)?;

    let mut services = solve_services(&options);

    match &exporter {
        DefinitionExporter::Local(path) => {
            let filesend = FileSendPacketServer::new(super::FileSendPacketImpl::with_limits(
                path,
                options.file_transfer_limits,
            ))
            .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
            .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);
            services.push(GrpcServer::FileSendPacket(filesend));
        }
        DefinitionExporter::Docker(request) | DefinitionExporter::OCI(request) => {
            let filesend = FileSendServer::new(super::FileSendImpl::new(request.path.as_path()))
                .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
                .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);
            services.push(GrpcServer::FileSend(filesend));
        }
    }

    let tear_down_handler = driver.begin_solve()?;
    let (solve_request, build_ref) =
        build_definition_solve_request(definition, &exporter, &options, &session_id, build_ref);

    let response = execute_solve(
        driver,
        &session_id,
        solve_request,
        services,
        tear_down_handler,
        deadline,
    )
    .await?;

    Ok(DefinitionSolveResult {
        build_ref,
        exporter_response: response.exporter_response,
    })
}

pub(crate) async fn solve_moby_image(
    driver: &moby::Moby,
    request: MobyImageBuildRequest,
) -> Result<DefinitionSolveResult, GrpcError> {
    let MobyImageBuildRequest {
        mut definition,
        image_config,
        platform,
        tag,
        options,
    } = request;
    validate_image_tag(&tag)?;
    if platform.os.trim().is_empty() || platform.architecture.trim().is_empty() {
        return Err(tonic::Status::invalid_argument(
            "image platform must specify both OS and architecture",
        )
        .into());
    }
    validate_image_config(&image_config, &platform)?;
    // Remove the empty `Locations` entries that `bollard-llb` records for each
    // real vertex, exactly as the `SolveDefinition` boundary does, so both
    // direct-solve paths send the same definition shape to BuildKit.
    normalize_empty_source_locations(&mut definition);
    validate_definition(&definition, &options.ssh)?;
    let config = serde_json::to_vec(&image_config).map_err(|error| {
        tonic::Status::invalid_argument(format!("image configuration is not serializable: {error}"))
    })?;

    let services = solve_services(&options);

    let build_ref = BuildRef::random();
    let outer_request = build_moby_image_outer_request(&tag, &platform, &options);
    let response = gateway::solve(
        driver,
        gateway::GatewaySolve {
            definition,
            outer_request,
            services,
            result_metadata: HashMap::from([(String::from("containerimage.config"), config)]),
            cache_imports: options
                .cache_from
                .iter()
                .map(frontend_cache_entry)
                .collect(),
            build_ref: build_ref.clone(),
            timeout: options.timeout,
        },
    )
    .await?;
    Ok(DefinitionSolveResult {
        build_ref,
        exporter_response: response.exporter_response,
    })
}

/// Validate that the requested image tag is exactly one image reference.
///
/// The Moby exporter reads its `name` attribute as a comma-separated list and
/// turns each entry into a separate tag, so a comma must be rejected to keep
/// the one-request-one-image contract.
fn validate_image_tag(tag: &str) -> Result<(), GrpcError> {
    if tag.trim().is_empty() || tag.contains('\n') || tag.contains('\r') || tag.contains(',') {
        return Err(tonic::Status::invalid_argument(
            "image tag must be one non-empty single-line image reference; a comma-separated tag list is not supported",
        )
        .into());
    }
    Ok(())
}

fn build_moby_image_outer_request(
    tag: &str,
    platform: &super::build::ImageBuildPlatform,
    options: &DefinitionSolveOptions,
) -> SolveRequest {
    // The Gateway coordinator owns `r#ref`, `session`, `frontend` and
    // `definition`; it sets or clears them before sending the outer Control
    // solve. Leave all four at their defaults here.
    SolveRequest {
        frontend_attrs: HashMap::from([(String::from("platform"), platform.to_string())]),
        exporter_deprecated: String::from("moby"),
        exporter_attrs_deprecated: HashMap::from([
            (String::from("type"), String::from("docker")),
            (String::from("name"), tag.to_string()),
        ]),
        cache: Some(CacheOptions {
            exports: options.cache_to.clone(),
            ..Default::default()
        }),
        entitlements: options
            .entitlements
            .iter()
            .map(|entitlement| entitlement.as_str().to_string())
            .collect(),
        ..Default::default()
    }
}

/// Convert a control-plane cache entry into the Gateway solve representation.
fn frontend_cache_entry(
    entry: &bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry,
) -> bollard_buildkit_proto::moby::buildkit::v1::frontend::CacheOptionsEntry {
    bollard_buildkit_proto::moby::buildkit::v1::frontend::CacheOptionsEntry {
        r#type: entry.r#type.clone(),
        attrs: entry.attrs.clone(),
    }
}

/// Build the session providers shared by every definition solve.
///
/// The `Local`-exporter `FileSendPacket` service is added by
/// `solve_definition` only, because the Moby image build never exports to a
/// local directory.
fn solve_services(options: &DefinitionSolveOptions) -> Vec<GrpcServer> {
    let mut auth_provider = super::AuthProvider::new();
    for (host, credentials) in &options.credentials {
        auth_provider.set_docker_credentials(host, credentials.clone());
    }
    let auth = AuthServer::new(auth_provider);
    let secrets = SecretsServer::new(super::SecretProvider::new(options.secrets.clone()))
        .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
        .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);
    let mut services = vec![GrpcServer::Auth(auth), GrpcServer::Secrets(secrets)];
    if !options.ssh.is_empty() {
        services.push(GrpcServer::Ssh(
            SshServer::new(super::SshProvider::new(options.ssh.clone()))
                .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
                .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE),
        ));
    }
    if !options.local_mounts.is_empty() {
        let mounts = options
            .local_mounts
            .iter()
            .map(|(name, mount)| (name.clone(), Arc::clone(&mount.root)))
            .collect();
        services.push(GrpcServer::FileSync(
            FileSyncServer::new(super::filesync::FileSyncImpl::new(mounts))
                .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
                .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE),
        ));
    }
    services
}

/// Validate the image-config fields required by the Moby exporter.
///
/// This checks for non-empty top-level `os` and `architecture` strings matching
/// the requested platform, and a nested `config` object. In particular, it
/// catches missing top-level platform fields before the image is stored.
fn validate_image_config(
    image_config: &serde_json::Value,
    platform: &super::build::ImageBuildPlatform,
) -> Result<(), GrpcError> {
    let object = image_config.as_object().ok_or_else(|| {
        tonic::Status::invalid_argument("image configuration must be a JSON object")
    })?;

    let os = object
        .get("os")
        .and_then(serde_json::Value::as_str)
        .filter(|os| !os.trim().is_empty())
        .ok_or_else(|| {
            tonic::Status::invalid_argument(
                "image configuration must contain a non-empty top-level `os` string",
            )
        })?;
    let architecture = object
        .get("architecture")
        .and_then(serde_json::Value::as_str)
        .filter(|architecture| !architecture.trim().is_empty())
        .ok_or_else(|| {
            tonic::Status::invalid_argument(
                "image configuration must contain a non-empty top-level `architecture` string",
            )
        })?;
    let config = object.get("config").ok_or_else(|| {
        tonic::Status::invalid_argument(
            "image configuration must contain a nested `config` object with runtime settings",
        )
    })?;
    if !config.is_object() {
        return Err(tonic::Status::invalid_argument(
            "image configuration `config` field must be a JSON object",
        )
        .into());
    }

    if os != platform.os || architecture != platform.architecture {
        return Err(tonic::Status::invalid_argument(format!(
            "image configuration platform `{os}/{architecture}` must match the requested platform `{}`",
            platform
        ))
        .into());
    }

    Ok(())
}

fn build_definition_solve_request(
    mut definition: bollard_buildkit_proto::pb::Definition,
    exporter: &DefinitionExporter,
    options: &DefinitionSolveOptions,
    session_id: &str,
    build_ref: Option<BuildRef>,
) -> (SolveRequest, BuildRef) {
    normalize_empty_source_locations(&mut definition);
    let build_ref = build_ref.unwrap_or_default();

    let (exporter_type, exporter_attrs, exporters) = match exporter {
        DefinitionExporter::Local(_) => {
            let exporters = vec![Exporter {
                r#type: String::from("local"),
                attrs: HashMap::new(),
            }];
            (String::from("local"), HashMap::new(), exporters)
        }
        DefinitionExporter::Docker(request) => {
            let attrs = request.output.clone().into_map();
            let exporters = vec![Exporter {
                r#type: String::from("docker"),
                attrs: attrs.clone(),
            }];
            (String::from("docker"), attrs, exporters)
        }
        DefinitionExporter::OCI(request) => {
            let attrs = request.output.clone().into_map();
            let exporters = vec![Exporter {
                r#type: String::from("oci"),
                attrs: attrs.clone(),
            }];
            (String::from("oci"), attrs, exporters)
        }
    };

    (
        SolveRequest {
            r#ref: String::from(build_ref.clone()),
            cache: Some(CacheOptions {
                export_ref_deprecated: String::new(),
                import_refs_deprecated: Vec::new(),
                export_attrs_deprecated: HashMap::new(),
                exports: options.cache_to.clone(),
                imports: options.cache_from.clone(),
            }),
            definition: Some(definition),
            entitlements: options
                .entitlements
                .iter()
                .map(|entitlement| entitlement.as_str().to_string())
                .collect(),
            exporter_deprecated: exporter_type,
            exporter_attrs_deprecated: exporter_attrs,
            frontend: String::new(),
            frontend_attrs: HashMap::new(),
            frontend_inputs: HashMap::new(),
            session: String::from(session_id),
            exporters,
            internal: false,
            source_policy: None,
            enable_session_exporter: false,
            source_policy_session: String::new(),
            compatibility_version: 0,
            proxy_network: false,
        },
        build_ref,
    )
}

fn validate_definition(
    definition: &bollard_buildkit_proto::pb::Definition,
    registered_ssh: &HashMap<String, super::SshAgentSource>,
) -> Result<(), GrpcError> {
    for (index, bytes) in definition.def.iter().enumerate() {
        let operation =
            bollard_buildkit_proto::pb::Op::decode(bytes.as_slice()).map_err(|error| {
                GrpcError::InvalidDefinition {
                    index,
                    reason: format!("operation protobuf could not be decoded: {error}"),
                }
            })?;

        match operation.op {
            Some(bollard_buildkit_proto::pb::op::Op::Source(source)) => {
                if source.identifier.starts_with("local://")
                    && source.attrs.contains_key("local.session")
                {
                    return Err(GrpcError::InvalidDefinition {
                        index,
                        reason: String::from(
                            "direct solves do not support an explicit `local.session`; omit the attribute so the active solve session is used",
                        ),
                    });
                }
            }
            Some(bollard_buildkit_proto::pb::op::Op::Exec(exec)) => {
                for mount in &exec.mounts {
                    if mount.mount_type != bollard_buildkit_proto::pb::MountType::Ssh as i32 {
                        continue;
                    }

                    let (id, optional) = mount.ssh_opt.as_ref().map_or(
                        (super::DEFAULT_SSH_AGENT_ID, false),
                        |ssh| {
                            let id = if ssh.id.is_empty() {
                                super::DEFAULT_SSH_AGENT_ID
                            } else {
                                ssh.id.as_str()
                            };
                            (id, ssh.optional)
                        },
                    );

                    if !optional && !registered_ssh.contains_key(id) {
                        return Err(GrpcError::InvalidDefinition {
                            index,
                            reason: format!(
                                "a non-optional SSH mount requires agent `{id}`; register one with `set_ssh_agent` or `enable_ssh(true)`, or mark the mount optional"
                            ),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn normalize_empty_source_locations(definition: &mut bollard_buildkit_proto::pb::Definition) {
    if let Some(source) = definition.source.as_mut() {
        source
            .locations
            .retain(|_, locations| !locations.locations.is_empty());
    }
}

async fn execute_solve<D: Driver>(
    driver: &D,
    session_id: &str,
    request: SolveRequest,
    services: Vec<GrpcServer>,
    tear_down_handler: Box<dyn DriverTearDownHandler>,
    deadline: Option<Instant>,
) -> Result<SolveResponse, GrpcError> {
    execute_solve_with_teardown_timeout(
        driver,
        session_id,
        request,
        services,
        tear_down_handler,
        deadline,
        TEAR_DOWN_TIMEOUT,
    )
    .await
}

async fn execute_solve_with_teardown_timeout<D: Driver>(
    driver: &D,
    session_id: &str,
    request: SolveRequest,
    services: Vec<GrpcServer>,
    tear_down_handler: Box<dyn DriverTearDownHandler>,
    deadline: Option<Instant>,
    teardown_timeout: Duration,
) -> Result<SolveResponse, GrpcError> {
    let mut tear_down_guard = TearDownGuard::with_timeout(tear_down_handler, teardown_timeout);
    let handle = match run_until(deadline, "solve", driver.grpc_handle(session_id, services)).await
    {
        Ok(handle) => handle,
        Err(error) => {
            // A driver may have created resources before gRPC setup failed.
            if let Err(teardown_error) = tear_down_guard.tear_down().await {
                warn!("failed to tear down BuildKit driver after gRPC setup failure: {teardown_error}");
            }
            return Err(error);
        }
    };

    let mut control_client = handle
        .control_client
        .max_decoding_message_size(DEFAULT_MAX_RECV_MSG_SIZE)
        .max_encoding_message_size(DEFAULT_MAX_SEND_MSG_SIZE);

    debug!(
        "sending solve request: {:?}",
        SolveRequestSummary::from(&request)
    );
    let solve_result = match run_until(
        deadline,
        "solve",
        control_client.solve(request).map_err(GrpcError::from),
    )
    .await
    {
        Ok(response) => Ok(response.into_inner()),
        Err(error) => Err(error),
    };
    debug!("solve completed: success={}", solve_result.is_ok());

    let tear_down_result = tear_down_guard.tear_down().await;

    // Preserve the original operation failure when cleanup also fails.
    match solve_result {
        Err(error) => {
            if let Err(teardown_error) = tear_down_result {
                warn!("failed to tear down BuildKit driver after solve failure: {teardown_error}");
            }
            Err(error)
        }
        Ok(response) => tear_down_result.map(|_| response),
    }
}

async fn run_until<F, T>(
    deadline: Option<Instant>,
    label: &'static str,
    future: F,
) -> Result<T, GrpcError>
where
    F: std::future::Future<Output = Result<T, GrpcError>>,
{
    match deadline {
        Some(deadline) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::timeout(remaining, future).await.map_err(|_| {
                GrpcError::from(tonic::Status::deadline_exceeded(format!(
                    "{label} timed out"
                )))
            })?
        }
        None => future.await,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        pin::Pin,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
    };

    use bollard_buildkit_proto::moby::buildkit::v1::{
        control_server::{Control, ControlServer},
        BuildHistoryEvent, BuildHistoryRequest, BytesMessage, DiskUsageRequest, DiskUsageResponse,
        InfoRequest, InfoResponse, ListWorkersRequest, ListWorkersResponse, PruneRequest,
        SolveResponse, StatusRequest, StatusResponse, UpdateBuildHistoryRequest,
        UpdateBuildHistoryResponse, UsageRecord,
    };
    use futures_util::{stream::Empty, FutureExt};
    use tempfile::tempdir;
    use tokio::{
        net::TcpListener,
        sync::{oneshot, Notify},
    };
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{
        transport::{Endpoint, Server},
        Request, Response, Status,
    };

    use super::*;

    tokio::task_local! {
        pub(super) static POST_SOLVE_DRAIN: Arc<Notify>;
    }

    struct TestDriver {
        endpoint: Endpoint,
        setup_error: Option<Status>,
        setup_pending: bool,
        setup_panic: bool,
        session_ids: Arc<Mutex<Vec<String>>>,
        service_names: Arc<Mutex<Vec<String>>>,
        teardown: TestTearDown,
    }

    impl Driver for TestDriver {
        async fn grpc_handle(
            &self,
            session_id: &str,
            _services: Vec<GrpcServer>,
        ) -> Result<GrpcHandle, GrpcError> {
            self.session_ids
                .lock()
                .expect("session IDs mutex is not poisoned")
                .push(String::from(session_id));
            self.service_names
                .lock()
                .expect("service names mutex is not poisoned")
                .extend(_services.iter().flat_map(GrpcServer::names));

            if let Some(error) = &self.setup_error {
                return Err(error.clone().into());
            }
            if self.setup_pending {
                std::future::pending::<()>().await;
            }
            if self.setup_panic {
                panic!("grpc setup panicked");
            }

            let interceptor = DriverInterceptor {
                session_id: String::from(session_id),
                metadata_grpc_method: Vec::new(),
                build_ref: None,
            };

            let channel = self.endpoint.connect().await?;
            Ok(GrpcHandle::new(channel, interceptor))
        }

        fn begin_solve(&self) -> Result<Box<dyn DriverTearDownHandler>, GrpcError> {
            Ok(Box::new(self.teardown.clone()))
        }
    }

    #[derive(Clone, Default)]
    struct TestTearDown {
        calls: Arc<AtomicUsize>,
        error: Option<Status>,
        started: Option<Arc<Notify>>,
    }

    impl DriverTearDownHandler for TestTearDown {
        fn tear_down(
            &self,
        ) -> Pin<Box<dyn futures_core::Future<Output = Result<(), GrpcError>> + Send + 'static>>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.started {
                started.notify_one();
            }
            let result = self
                .error
                .clone()
                .map_or(Ok(()), |error| Err(GrpcError::from(error)));
            Box::pin(std::future::ready(result))
        }
    }

    struct BlockingTearDown {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        cancelled: Arc<AtomicBool>,
    }

    impl DriverTearDownHandler for BlockingTearDown {
        fn tear_down(
            &self,
        ) -> Pin<Box<dyn futures_core::Future<Output = Result<(), GrpcError>> + Send + 'static>>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            let cancelled = Arc::clone(&self.cancelled);

            struct CancellationFlag(Arc<AtomicBool>);

            impl Drop for CancellationFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }

            Box::pin(async move {
                let _cancellation_flag = CancellationFlag(cancelled);
                std::future::pending::<()>().await;
                #[allow(unreachable_code)]
                Ok(())
            })
        }
    }

    struct TestControl {
        solve_error: Option<Status>,
        solve_pending: bool,
        progress: Option<Arc<TestProgress>>,
    }

    type EmptyUsageRecords = Empty<Result<UsageRecord, Status>>;
    type RpcStream<T> = Pin<Box<dyn futures_core::Stream<Item = Result<T, Status>> + Send>>;

    #[derive(Default)]
    struct TestProgress {
        solve_gate: Option<Notify>,
        hold_headers: bool,
        tail_gate: Option<Notify>,
        status_error: Option<Status>,
        solve_refs: Mutex<Vec<String>>,
        status_refs: Mutex<Vec<String>>,
        session_closed: Arc<Notify>,
        rpc_dropped: Arc<Notify>,
    }

    struct NotifyOnDrop(Arc<Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    fn progress_batch(name: &str) -> StatusResponse {
        StatusResponse {
            vertexes: vec![bollard_buildkit_proto::moby::buildkit::v1::Vertex {
                name: name.to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    type EmptyBuildHistoryEvents = Empty<Result<BuildHistoryEvent, Status>>;

    #[tonic::async_trait]
    impl Control for TestControl {
        type PruneStream = EmptyUsageRecords;
        type StatusStream = RpcStream<StatusResponse>;
        type SessionStream = RpcStream<BytesMessage>;
        type ListenBuildHistoryStream = EmptyBuildHistoryEvents;

        async fn disk_usage(
            &self,
            _request: Request<DiskUsageRequest>,
        ) -> Result<Response<DiskUsageResponse>, Status> {
            Err(Status::unimplemented("test service"))
        }

        async fn prune(
            &self,
            _request: Request<PruneRequest>,
        ) -> Result<Response<Self::PruneStream>, Status> {
            Err(Status::unimplemented("test service"))
        }

        async fn solve(
            &self,
            request: Request<SolveRequest>,
        ) -> Result<Response<SolveResponse>, Status> {
            if let Some(progress) = &self.progress {
                progress
                    .solve_refs
                    .lock()
                    .unwrap()
                    .push(request.into_inner().r#ref);
                if let Some(gate) = &progress.solve_gate {
                    let _drop = NotifyOnDrop(Arc::clone(&progress.rpc_dropped));
                    gate.notified().await;
                }
            }
            if self.solve_pending {
                std::future::pending::<()>().await;
            }
            match &self.solve_error {
                Some(error) => Err(error.clone()),
                None => Ok(Response::new(SolveResponse {
                    exporter_response: HashMap::from([(
                        String::from("exported-ref"),
                        String::from("sha256:test"),
                    )]),
                })),
            }
        }

        async fn status(
            &self,
            request: Request<StatusRequest>,
        ) -> Result<Response<Self::StatusStream>, Status> {
            let Some(progress) = self.progress.clone() else {
                return Err(Status::unimplemented("test service"));
            };
            progress
                .status_refs
                .lock()
                .unwrap()
                .push(request.into_inner().r#ref);
            if progress.hold_headers {
                let _drop = NotifyOnDrop(Arc::clone(&progress.rpc_dropped));
                std::future::pending::<()>().await;
            }
            if let Some(error) = &progress.status_error {
                return Err(error.clone());
            }
            Ok(Response::new(Box::pin(async_stream::try_stream! {
                yield progress_batch("build");
                if let Some(gate) = &progress.tail_gate {
                    gate.notified().await;
                    yield progress_batch("push");
                }
            })))
        }

        async fn session(
            &self,
            request: Request<tonic::Streaming<BytesMessage>>,
        ) -> Result<Response<Self::SessionStream>, Status> {
            let Some(progress) = &self.progress else {
                return Err(Status::unimplemented("test service"));
            };
            let closed = Arc::clone(&progress.session_closed);
            let mut inbound = request.into_inner();
            tokio::spawn(async move {
                while let Ok(Some(_)) = inbound.message().await {}
                closed.notify_one();
            });
            Ok(Response::new(Box::pin(futures_util::stream::pending())))
        }

        async fn list_workers(
            &self,
            _request: Request<ListWorkersRequest>,
        ) -> Result<Response<ListWorkersResponse>, Status> {
            Err(Status::unimplemented("test service"))
        }

        async fn info(
            &self,
            _request: Request<InfoRequest>,
        ) -> Result<Response<InfoResponse>, Status> {
            Err(Status::unimplemented("test service"))
        }

        async fn listen_build_history(
            &self,
            _request: Request<BuildHistoryRequest>,
        ) -> Result<Response<Self::ListenBuildHistoryStream>, Status> {
            Err(Status::unimplemented("test service"))
        }

        async fn update_build_history(
            &self,
            _request: Request<UpdateBuildHistoryRequest>,
        ) -> Result<Response<UpdateBuildHistoryResponse>, Status> {
            Err(Status::unimplemented("test service"))
        }
    }

    async fn start_test_server(
        solve_error: Option<Status>,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        start_test_server_with_pending(solve_error, false).await
    }

    async fn start_pending_solve_server(
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        start_test_server_with_pending(None, true).await
    }

    async fn start_test_server_with_pending(
        solve_error: Option<Status>,
        solve_pending: bool,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        start_control(TestControl {
            solve_error,
            solve_pending,
            progress: None,
        })
        .await
    }

    async fn start_control(
        control: TestControl,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_sender, shutdown_receiver) = oneshot::channel();
        let server = Server::builder()
            .add_service(ControlServer::new(control))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async move {
                let _ = shutdown_receiver.await;
            });
        let handle = tokio::spawn(async move {
            server.await.unwrap();
        });

        (address, shutdown_sender, handle)
    }

    async fn stop_test_server(
        shutdown_sender: oneshot::Sender<()>,
        handle: tokio::task::JoinHandle<()>,
    ) {
        let _ = shutdown_sender.send(());
        handle.await.unwrap();
    }

    fn progress_args() -> (
        ImageRegistryOutput,
        ImageBuildFrontendOptions,
        ImageBuildLoadInput,
    ) {
        (
            ImageRegistryOutput::builder("example.invalid/image")
                .push(true)
                .consume(),
            ImageBuildFrontendOptions::builder().build(),
            ImageBuildLoadInput::Upload(bytes::Bytes::new()),
        )
    }

    fn test_progress(
        driver: &TestDriver,
    ) -> impl futures_core::Stream<Item = Result<StatusResponse, GrpcError>> + Send + '_ {
        let (output, frontend, input) = progress_args();
        registry_with_progress(
            driver,
            move |session_id, services| async move { driver.grpc_handle(&session_id, services).await },
            output,
            frontend,
            input,
            None,
            None,
        )
    }

    async fn progress_server(
        progress: Arc<TestProgress>,
        solve_error: Option<Status>,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        start_control(TestControl {
            solve_error,
            solve_pending: false,
            progress: Some(progress),
        })
        .await
    }

    #[tokio::test]
    async fn progress_yields_live_updates_and_drains_after_solve() {
        let state = Arc::new(TestProgress {
            solve_gate: Some(Notify::new()),
            tail_gate: Some(Notify::new()),
            ..Default::default()
        });
        let (addr, shutdown, server) = progress_server(Arc::clone(&state), None).await;
        let driver = test_driver(addr);
        let mut stream = Box::pin(test_progress(&driver));
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            progress_batch("build")
        );
        assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 0);
        state.solve_gate.as_ref().unwrap().notify_one();
        let drain = Arc::new(Notify::new());
        POST_SOLVE_DRAIN.scope(Arc::clone(&drain), async {
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    item = stream.next() => panic!("progress ended before the trailing batch: {item:?}"),
                    () = drain.notified() => {}
                }
            }).await.unwrap();
        }).await;
        state.tail_gate.as_ref().unwrap().notify_one();
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            progress_batch("push")
        );
        assert!(stream.next().await.is_none());
        assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *state.solve_refs.lock().unwrap(),
            *state.status_refs.lock().unwrap()
        );
        stop_test_server(shutdown, server).await;
    }

    #[tokio::test]
    async fn progress_waits_for_solve_after_status_eof_and_uses_distinct_refs() {
        let state = Arc::new(TestProgress {
            solve_gate: Some(Notify::new()),
            ..Default::default()
        });
        let (addr, shutdown, server) = progress_server(Arc::clone(&state), None).await;
        let driver = test_driver(addr);
        let mut first = Box::pin(test_progress(&driver));
        let mut second = Box::pin(test_progress(&driver));
        let (first_batch, second_batch) = tokio::join!(first.next(), second.next());
        assert_eq!(first_batch.unwrap().unwrap(), progress_batch("build"));
        assert_eq!(second_batch.unwrap().unwrap(), progress_batch("build"));
        assert!(first.next().now_or_never().is_none());
        assert!(second.next().now_or_never().is_none());
        let mut status_refs = state.status_refs.lock().unwrap().clone();
        status_refs.sort();
        assert_eq!(status_refs.len(), 2);
        assert_ne!(status_refs[0], status_refs[1]);
        let mut solve_refs = state.solve_refs.lock().unwrap().clone();
        solve_refs.sort();
        assert_eq!(solve_refs, status_refs);
        state.solve_gate.as_ref().unwrap().notify_waiters();
        let (first_end, second_end) = tokio::join!(first.next(), second.next());
        assert!(first_end.is_none());
        assert!(second_end.is_none());
        assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 2);
        stop_test_server(shutdown, server).await;
    }

    #[tokio::test]
    async fn progress_operation_errors_precede_teardown_errors() {
        for (state, solve_error, expected) in [
            (
                TestProgress {
                    hold_headers: true,
                    solve_gate: Some(Notify::new()),
                    ..Default::default()
                },
                Some(Status::internal("solve failure")),
                "solve failure",
            ),
            (
                TestProgress {
                    status_error: Some(Status::aborted("status failure")),
                    solve_gate: Some(Notify::new()),
                    ..Default::default()
                },
                None,
                "status failure",
            ),
            (TestProgress::default(), None, "teardown failure"),
        ] {
            let state = Arc::new(state);
            let (addr, shutdown, server) = progress_server(Arc::clone(&state), solve_error).await;
            let mut driver = test_driver(addr);
            driver.teardown.error = Some(Status::unavailable("teardown failure"));
            let mut stream = Box::pin(test_progress(&driver));
            if expected == "solve failure" {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while state.status_refs.lock().unwrap().is_empty() {
                        tokio::select! {
                            biased;
                            item = stream.next() => panic!("unexpected progress: {item:?}"),
                            () = tokio::task::yield_now() => {}
                        }
                    }
                })
                .await
                .unwrap();
                state.solve_gate.as_ref().unwrap().notify_one();
            }
            let error = loop {
                match stream.next().await.unwrap() {
                    Ok(_) => {}
                    Err(error) => break error,
                }
            };
            assert!(matches!(error, GrpcError::TonicStatus { err } if err.message() == expected));
            assert!(stream.next().await.is_none());
            assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 1);
            if expected != "teardown failure" {
                tokio::time::timeout(Duration::from_secs(2), state.rpc_dropped.notified())
                    .await
                    .unwrap();
            }
            stop_test_server(shutdown, server).await;
        }

        let mut driver = failing_test_driver();
        driver.teardown.error = Some(Status::unavailable("teardown failure"));
        let mut stream = Box::pin(test_progress(&driver));
        assert!(
            matches!(stream.next().await.unwrap(), Err(GrpcError::TonicStatus { err }) if err.message() == "grpc setup failed")
        );
        assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 1);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn progress_timeout_covers_each_pending_read_after_solve() {
        for reading_headers in [true, false] {
            let solve =
                std::future::ready(Ok(tonic::Response::new(SolveResponse::default()))).fuse();
            tokio::pin!(solve);
            if !reading_headers {
                read_progress(solve.as_mut(), std::future::ready(Ok(())))
                    .await
                    .unwrap();
                tokio::time::advance(STATUS_DRAIN_TIMEOUT * 2).await;
                read_progress(solve.as_mut(), std::future::ready(Ok(())))
                    .await
                    .unwrap();
            }
            let started = tokio::time::Instant::now();
            let result =
                read_progress(solve.as_mut(), std::future::pending::<Result<(), Status>>()).await;
            assert!(
                matches!(result, Err(GrpcError::TonicStatus { err }) if err.code() == tonic::Code::DeadlineExceeded)
            );
            assert_eq!(started.elapsed(), STATUS_DRAIN_TIMEOUT);
        }
    }

    #[tokio::test]
    async fn progress_drop_cancels_remote_session_and_solve() {
        let state = Arc::new(TestProgress {
            solve_gate: Some(Notify::new()),
            tail_gate: Some(Notify::new()),
            ..Default::default()
        });
        let (addr, shutdown, server) = progress_server(Arc::clone(&state), None).await;
        let driver = buildkitd::BuildkitDaemon::new(
            Endpoint::from_shared(format!("http://{addr}")).unwrap(),
        );
        let (output, frontend, input) = progress_args();
        let stream = driver.registry_with_progress(output, frontend, input, None, None);
        fn assert_send(_: &impl Send) {}
        assert_send(&stream);
        let mut stream = Box::pin(stream);
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            progress_batch("build")
        );
        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), state.session_closed.notified())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), state.rpc_dropped.notified())
            .await
            .unwrap();
        stop_test_server(shutdown, server).await;
    }

    #[tokio::test]
    async fn progress_drop_during_setup_runs_teardown() {
        let mut driver = pending_test_driver();
        let started = Arc::new(Notify::new());
        driver.teardown.started = Some(Arc::clone(&started));
        let mut stream = Box::pin(test_progress(&driver));
        assert!(stream.next().now_or_never().is_none());
        assert_eq!(driver.session_ids.lock().unwrap().len(), 1);
        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        assert_eq!(driver.teardown.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn progress_cleanup_falls_back_when_worker_cannot_receive_payload() {
        let teardown = TestTearDown::default();
        let mut cleanup = ProgressCleanupGuard(Some(ProgressCleanup {
            bridge: None,
            handler: Arc::new(teardown.clone()),
        }));
        let (ready_tx, ready_rx) = oneshot::channel();
        let (payload_tx, payload_rx) = oneshot::channel();
        drop(payload_rx);
        ready_tx
            .send(payload_tx)
            .unwrap_or_else(|_| panic!("ready receiver disappeared"));
        let (_result_tx, result_rx) = oneshot::channel();
        cleanup
            .finish_with_worker(ready_rx, result_rx)
            .await
            .unwrap();
        drop(cleanup);
        assert_eq!(teardown.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn progress_spawn_failure_fallback_survives_runtime_shutdown() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = Arc::new(Notify::new());
        let teardown = TestTearDown {
            started: Some(Arc::clone(&started)),
            ..Default::default()
        };
        let payload = Mutex::new(Some(ProgressCleanup {
            bridge: None,
            handler: Arc::new(teardown.clone()),
        }));

        {
            let _entered = runtime.enter();
            // Exercise the worker spawn failure path without exhausting OS threads.
            ProgressCleanupGuard::fallback(&payload);
        }
        assert!(payload.lock().unwrap().is_none());
        assert_eq!(teardown.calls.load(Ordering::SeqCst), 0);
        drop(runtime);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), started.notified())
                    .await
                    .unwrap();
            });
        assert_eq!(teardown.calls.load(Ordering::SeqCst), 1);
    }

    async fn hold_session_bridge() -> (SessionBridge, std::sync::mpsc::Sender<()>) {
        let (started, running) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let bridge = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = wait.recv();
            Ok((0, 0))
        });
        running.await.unwrap();
        (SessionBridge(bridge), release)
    }

    #[tokio::test]
    async fn progress_cleanup_keeps_ownership_after_waiter_drops() {
        let (bridge, release) = hold_session_bridge().await;
        let started = Arc::new(Notify::new());
        let teardown = TestTearDown {
            started: Some(Arc::clone(&started)),
            ..Default::default()
        };
        let mut cleanup = ProgressCleanupGuard(Some(ProgressCleanup {
            bridge: Some(bridge),
            handler: Arc::new(teardown.clone()),
        }));
        let (ready, result) = ProgressCleanupGuard::start_worker(Arc::default());
        let sender = ready.await.unwrap();
        let (ready_tx, ready_rx) = oneshot::channel();
        ready_tx
            .send(sender)
            .unwrap_or_else(|_| panic!("ready receiver disappeared"));

        let mut finishing = Box::pin(cleanup.finish_with_worker(ready_rx, result));
        assert!(finishing.as_mut().now_or_never().is_none());
        drop(finishing);
        assert!(cleanup.0.is_none());
        drop(cleanup);

        assert_eq!(teardown.calls.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        assert_eq!(teardown.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn progress_cleanup_runs_teardown_after_bridge_join_timeout() {
        let (bridge, release) = hold_session_bridge().await;
        let teardown = TestTearDown::default();
        let mut cleanup = ProgressCleanup {
            bridge: Some(bridge),
            handler: Arc::new(teardown.clone()),
        };
        let finishing = cleanup.run();
        tokio::pin!(finishing);
        assert!(finishing.as_mut().now_or_never().is_none());
        tokio::time::advance(SESSION_CLOSE_TIMEOUT).await;
        let result = finishing.await;
        release.send(()).unwrap();
        assert!(
            matches!(result, Err(GrpcError::TonicStatus { err }) if err.message() == "BuildKit session bridge did not close")
        );
        assert_eq!(teardown.calls.load(Ordering::SeqCst), 1);
    }

    fn test_driver(address: SocketAddr) -> TestDriver {
        TestDriver {
            endpoint: Endpoint::from_shared(format!("http://{address}")).unwrap(),
            setup_error: None,
            setup_pending: false,
            setup_panic: false,
            session_ids: Arc::new(Mutex::new(Vec::new())),
            service_names: Arc::new(Mutex::new(Vec::new())),
            teardown: TestTearDown::default(),
        }
    }

    fn failing_test_driver() -> TestDriver {
        TestDriver {
            endpoint: Endpoint::from_static("http://127.0.0.1:1"),
            setup_error: Some(Status::internal("grpc setup failed")),
            setup_pending: false,
            setup_panic: false,
            session_ids: Arc::new(Mutex::new(Vec::new())),
            service_names: Arc::new(Mutex::new(Vec::new())),
            teardown: TestTearDown::default(),
        }
    }

    fn pending_test_driver() -> TestDriver {
        TestDriver {
            endpoint: Endpoint::from_static("http://127.0.0.1:1"),
            setup_error: None,
            setup_pending: true,
            setup_panic: false,
            session_ids: Arc::new(Mutex::new(Vec::new())),
            service_names: Arc::new(Mutex::new(Vec::new())),
            teardown: TestTearDown::default(),
        }
    }

    fn panicking_test_driver() -> TestDriver {
        TestDriver {
            endpoint: Endpoint::from_static("http://127.0.0.1:1"),
            setup_error: None,
            setup_pending: false,
            setup_panic: true,
            session_ids: Arc::new(Mutex::new(Vec::new())),
            service_names: Arc::new(Mutex::new(Vec::new())),
            teardown: TestTearDown::default(),
        }
    }

    fn teardown(calls: Arc<AtomicUsize>, error: Option<Status>) -> Box<dyn DriverTearDownHandler> {
        Box::new(TestTearDown {
            calls,
            error,
            started: None,
        })
    }

    fn teardown_with_started(
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
    ) -> Box<dyn DriverTearDownHandler> {
        Box::new(TestTearDown {
            calls,
            error: None,
            started: Some(started),
        })
    }

    fn blocking_teardown(
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        cancelled: Arc<AtomicBool>,
    ) -> Box<dyn DriverTearDownHandler> {
        Box::new(BlockingTearDown {
            calls,
            started,
            cancelled,
        })
    }

    fn status_code<T: std::fmt::Debug>(result: Result<T, GrpcError>) -> tonic::Code {
        match result {
            Err(GrpcError::TonicStatus { err }) => err.code(),
            other => panic!("expected tonic status error, got {other:?}"),
        }
    }

    async fn assert_teardown_timeout_case(driver: &TestDriver, deadline: Option<Instant>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        let result = execute_solve_with_teardown_timeout(
            driver,
            "session",
            SolveRequest::default(),
            Vec::new(),
            blocking_teardown(calls.clone(), started, cancelled.clone()),
            deadline,
            Duration::from_millis(5),
        )
        .await;

        assert_eq!(status_code(result), tonic::Code::DeadlineExceeded);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn definition_solve_request_has_definition_and_empty_frontend() {
        let (request, _) = build_definition_solve_request(
            bollard_buildkit_proto::pb::Definition::default(),
            &DefinitionExporter::Local(PathBuf::from("/out")),
            &DefinitionSolveOptions::default(),
            "session-id",
            None,
        );

        assert!(request.definition.is_some());
        assert!(request.frontend.is_empty());
        assert!(request.frontend_attrs.is_empty());
        assert!(request.frontend_inputs.is_empty());
        assert_eq!(request.exporter_deprecated, "local");
        assert!(request.exporter_attrs_deprecated.is_empty());
        assert_eq!(request.exporters.len(), 1);
        assert_eq!(request.exporters[0].r#type, "local");
        assert!(request.exporters[0].attrs.is_empty());
        assert_eq!(request.session, "session-id");
    }

    #[test]
    fn direct_definition_archive_exports_include_image_config() {
        let config = r#"{"os":"linux","architecture":"amd64","config":{"Cmd":["/bin/sh"]}}"#;
        let image = super::super::export::ImageExporterOutput::builder("example/app:test")
            .image_config_json(config)
            .dest(std::path::Path::new("image.tar"));

        for (exporter, expected) in [
            (DefinitionExporter::Docker(image.clone()), "docker"),
            (DefinitionExporter::OCI(image), "oci"),
        ] {
            let (request, _) = build_definition_solve_request(
                bollard_buildkit_proto::pb::Definition::default(),
                &exporter,
                &DefinitionSolveOptions::default(),
                "session-id",
                None,
            );
            assert!(request.definition.is_some());
            assert!(request.frontend.is_empty());
            assert_eq!(request.session, "session-id");
            assert_eq!(request.exporter_deprecated, expected);
            assert_eq!(request.exporters.len(), 1);
            assert_eq!(request.exporters[0].r#type, expected);
            assert_eq!(
                request.exporters[0].attrs,
                request.exporter_attrs_deprecated
            );
            assert_eq!(request.exporters[0].attrs["name"], "example/app:test");
            assert_eq!(request.exporters[0].attrs["containerimage.config"], config);
        }
    }

    #[tokio::test]
    async fn direct_definition_archive_exports_register_file_send() {
        for oci in [false, true] {
            let driver = failing_test_driver();
            let image = super::super::export::ImageExporterOutput::builder("example/app:test")
                .dest(std::path::Path::new("image.tar"));
            let exporter = if oci {
                DefinitionExporter::OCI(image)
            } else {
                DefinitionExporter::Docker(image)
            };
            let request = DefinitionSolveRequest::new(
                bollard_buildkit_proto::pb::Definition::default(),
                exporter,
            );
            assert!(solve_definition(&driver, request).await.is_err());
            let names = driver.service_names.lock().unwrap();
            assert!(names
                .iter()
                .any(|name| name == "/moby.filesync.v1.FileSend/diffcopy"));
        }
    }

    #[test]
    fn moby_image_request_sets_export_tag_and_platform() {
        let platform = super::super::build::ImageBuildPlatform {
            os: "linux".into(),
            architecture: "amd64".into(),
            variant: None,
        };
        let options = DefinitionSolveOptions::default();
        let request = build_moby_image_outer_request("example/app:test", &platform, &options);
        // The Gateway coordinator owns `r#ref`; the builder must leave it unset.
        assert!(request.r#ref.is_empty());
        assert_eq!(request.exporter_deprecated, "moby");
        assert_eq!(
            request
                .exporter_attrs_deprecated
                .get("type")
                .map(String::as_str),
            Some("docker")
        );
        assert_eq!(
            request
                .exporter_attrs_deprecated
                .get("name")
                .map(String::as_str),
            Some("example/app:test")
        );
        assert_eq!(
            request.frontend_attrs.get("platform").map(String::as_str),
            Some("linux/amd64")
        );
        assert!(request.frontend.is_empty());
        assert!(request.definition.is_none());
    }

    #[test]
    fn moby_image_outer_request_and_gateway_entry_carry_cache_entries() {
        let platform = super::super::build::ImageBuildPlatform {
            os: "linux".into(),
            architecture: "amd64".into(),
            variant: None,
        };
        let cache = bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry {
            r#type: String::from("registry"),
            attrs: HashMap::from([(String::from("ref"), String::from("example.com/cache"))]),
        };
        let options = DefinitionSolveOptionsBuilder::new()
            .cache_to(&cache)
            .cache_from(&cache)
            .build();

        let request = build_moby_image_outer_request("example/app:test", &platform, &options);
        let outer_cache = request.cache.as_ref().expect("cache options are set");
        // The outer solve only reads cache exports; imports travel on the
        // inner Gateway solve, which is asserted in the gateway tests.
        assert_eq!(outer_cache.exports.len(), 1);
        assert!(outer_cache.imports.is_empty());

        let gateway_entry = frontend_cache_entry(&cache);
        assert_eq!(gateway_entry.r#type, "registry");
        assert_eq!(
            gateway_entry.attrs.get("ref").map(String::as_str),
            Some("example.com/cache")
        );
    }

    #[test]
    fn image_tag_validation_rejects_empty_multiline_and_comma_tags() {
        validate_image_tag("example/app:dev").expect("a single reference is accepted");

        for tag in ["", "   ", "app\nnext", "app\rnext", "a/one:1,b/two:2"] {
            assert!(
                validate_image_tag(tag).is_err(),
                "tag should be rejected: {tag:?}"
            );
        }
    }

    #[test]
    fn image_config_validation_checks_document_shape_and_platform() {
        let platform = super::super::build::ImageBuildPlatform {
            os: "linux".into(),
            architecture: "amd64".into(),
            variant: None,
        };
        let config = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {
                "Entrypoint": ["/bin/app"],
                "Cmd": ["--serve"],
                "Labels": {"org.example": "test"}
            }
        });

        validate_image_config(&config, &platform).expect("image config is accepted");

        // This was the original failure: runtime settings alone are not the
        // image-config document expected by the Moby exporter.
        let config = serde_json::json!({"Entrypoint":["/bin/app"],"Cmd":["--serve"]});
        let error = validate_image_config(&config, &platform)
            .expect_err("bare runtime settings must be rejected");
        assert!(error.to_string().contains("`os`"));

        for config in [
            serde_json::json!(["not", "an", "object"]),
            serde_json::json!({"config": {}}),
            serde_json::json!({"os": "linux", "config": {}}),
            serde_json::json!({"os": "linux", "architecture": "amd64"}),
            serde_json::json!({"os": "linux", "architecture": "amd64", "config": []}),
        ] {
            assert!(
                validate_image_config(&config, &platform).is_err(),
                "config should be rejected: {config}"
            );
        }

        let mismatch = serde_json::json!({
            "os": "linux",
            "architecture": "arm64",
            "config": {}
        });
        let error = validate_image_config(&mismatch, &platform)
            .expect_err("a config/platform mismatch must be rejected");
        assert!(error
            .to_string()
            .contains("must match the requested platform"));
    }

    #[test]
    fn normalize_empty_source_locations_removes_empty_entries_only() {
        let mut definition = bollard_buildkit_proto::pb::Definition {
            source: Some(bollard_buildkit_proto::pb::Source {
                locations: std::collections::BTreeMap::from([
                    (
                        String::from("sha256:removed"),
                        bollard_buildkit_proto::pb::Locations {
                            locations: Vec::new(),
                        },
                    ),
                    (
                        String::from("sha256:kept"),
                        bollard_buildkit_proto::pb::Locations {
                            locations: vec![bollard_buildkit_proto::pb::Location {
                                source_index: 0,
                                ranges: Vec::new(),
                            }],
                        },
                    ),
                ]),
                infos: Vec::new(),
            }),
            ..Default::default()
        };

        normalize_empty_source_locations(&mut definition);

        let locations = &definition.source.as_ref().unwrap().locations;
        assert!(!locations.contains_key("sha256:removed"));
        assert!(locations.contains_key("sha256:kept"));
    }

    #[test]
    fn solve_request_summary_redacts_request_values() {
        let mut request = SolveRequest {
            r#ref: String::from("sensitive-build-reference"),
            session: String::from("sensitive-session-id"),
            definition: Some(bollard_buildkit_proto::pb::Definition {
                def: vec![b"sensitive-definition-bytes".to_vec()],
                ..Default::default()
            }),
            ..Default::default()
        };
        request
            .frontend_attrs
            .insert(String::from("secret-path"), String::from("/private"));

        let summary = SolveRequestSummary::from(&request);
        let rendered = format!("{summary:?}");

        assert_eq!(summary.definition_ops, 1);
        assert_eq!(summary.frontend_attrs, 1);
        assert!(!rendered.contains("sensitive-build-reference"));
        assert!(!rendered.contains("sensitive-session-id"));
        assert!(!rendered.contains("sensitive-definition-bytes"));
        assert!(!rendered.contains("secret-path"));
        assert!(!rendered.contains("/private"));
    }

    #[test]
    fn definition_solve_debug_output_redacts_sensitive_values() {
        let builder = DefinitionSolveOptionsBuilder::new()
            .credential(
                "sensitive-registry.example",
                DockerCredentials {
                    username: Some(String::from("sensitive-username")),
                    password: Some(String::from("sensitive-password")),
                    auth: Some(String::from("sensitive-auth")),
                    identitytoken: Some(String::from("sensitive-identity-token")),
                    registrytoken: Some(String::from("sensitive-registry-token")),
                    ..Default::default()
                },
            )
            .secret(
                "sensitive-secret-id",
                SecretSource::Env(String::from("sensitive-secret-source")),
            );
        let builder_debug = format!("{builder:?}");
        let options = builder.clone().build();
        let options_debug = format!("{options:?}");
        let request = DefinitionSolveRequest::new(
            bollard_buildkit_proto::pb::Definition {
                def: vec![b"sensitive-definition-bytes".to_vec()],
                metadata: [(String::from("private-metadata"), Default::default())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
            DefinitionExporter::Local(PathBuf::from("/sensitive-export-path")),
        )
        .with_options(options);
        let request_debug = format!("{request:?}");

        for rendered in [&builder_debug, &options_debug, &request_debug] {
            assert!(!rendered.contains("sensitive-registry.example"));
            assert!(!rendered.contains("sensitive-username"));
            assert!(!rendered.contains("sensitive-password"));
            assert!(!rendered.contains("sensitive-auth"));
            assert!(!rendered.contains("sensitive-identity-token"));
            assert!(!rendered.contains("sensitive-registry-token"));
            assert!(!rendered.contains("sensitive-secret-id"));
            assert!(!rendered.contains("sensitive-secret-source"));
            assert!(!rendered.contains("sensitive-definition-bytes"));
            assert!(!rendered.contains("private-metadata"));
            assert!(!rendered.contains("/sensitive-export-path"));
        }

        assert!(builder_debug.contains("credential_count: 1"));
        assert!(builder_debug.contains("secret_count: 1"));
        assert!(options_debug.contains("credential_count: 1"));
        assert!(options_debug.contains("secret_count: 1"));
        assert!(request_debug.contains("definition_ops: 1"));
        assert!(request_debug.contains("exporter: \"local\""));
        assert!(request_debug.contains("has_build_ref: false"));
    }

    #[test]
    fn definition_options_are_configured_through_builder() {
        let cache = bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry {
            r#type: String::from("local"),
            attrs: HashMap::new(),
        };
        let options = DefinitionSolveOptionsBuilder::new()
            .cache_to(&cache)
            .cache_from(&cache)
            .credential("registry.example", DockerCredentials::default())
            .secret("token", SecretSource::Env(String::from("TOKEN")))
            .enable_ssh(true)
            .set_ssh_agent(
                Some("deploy"),
                &super::super::SshAgentSource::Socket(PathBuf::from("/tmp/deploy-agent.sock")),
            )
            .enable_ssh(false)
            .timeout(Duration::from_secs(3))
            .max_files(2)
            .max_bytes(8)
            .build();

        assert_eq!(options.cache_to.len(), 1);
        assert_eq!(options.cache_from.len(), 1);
        assert!(options.credentials.contains_key("registry.example"));
        assert!(options.secrets.contains_key("token"));
        assert!(!options.ssh.contains_key(super::super::DEFAULT_SSH_AGENT_ID));
        assert!(options.ssh.contains_key("deploy"));
        assert_eq!(options.timeout, Some(Duration::from_secs(3)));
        assert_eq!(options.file_transfer_limits.max_files, Some(2));
        assert_eq!(options.file_transfer_limits.max_bytes, Some(8));
    }

    #[test]
    fn definition_options_enable_ssh_is_default_agent_sugar() {
        let options = DefinitionSolveOptionsBuilder::new()
            .enable_ssh(true)
            .build();

        assert_eq!(
            options.ssh.get(super::super::DEFAULT_SSH_AGENT_ID),
            Some(&super::super::SshAgentSource::DefaultAgentSocket)
        );
    }

    #[test]
    fn definition_solve_request_encodes_sorted_unique_entitlements() {
        let options = DefinitionSolveOptionsBuilder::new()
            .entitlement(Entitlement::SecurityInsecure)
            .entitlement(Entitlement::NetworkHost)
            .entitlement(Entitlement::SecurityInsecure)
            .build();
        let (request, build_ref) = build_definition_solve_request(
            bollard_buildkit_proto::pb::Definition::default(),
            &DefinitionExporter::Local(PathBuf::from("/out")),
            &options,
            "session-id",
            None,
        );

        assert!(!build_ref.as_ref().is_empty());
        assert_eq!(request.r#ref, build_ref.as_ref());
        assert_eq!(
            request.entitlements,
            vec![
                String::from("network.host"),
                String::from("security.insecure")
            ]
        );
    }

    #[tokio::test]
    async fn definition_solve_returns_build_ref_and_exporter_response() {
        let (address, shutdown_sender, handle) = start_test_server(None).await;
        let supplied_ref = BuildRef::random();
        let request = DefinitionSolveRequest::new(
            bollard_buildkit_proto::pb::Definition::default(),
            DefinitionExporter::Local(PathBuf::from("/out")),
        )
        .with_build_ref(supplied_ref.clone());

        let result = solve_definition(&test_driver(address), request)
            .await
            .expect("direct solve returns its result");

        stop_test_server(shutdown_sender, handle).await;
        assert_eq!(result.build_ref(), &supplied_ref);
        assert_eq!(
            result.exporter_response().get("exported-ref"),
            Some(&String::from("sha256:test"))
        );
        assert!(!format!("{result:?}").contains("sha256:test"));
    }

    #[tokio::test]
    async fn definition_solve_rejects_explicit_local_session() {
        let operation = bollard_buildkit_proto::pb::Op {
            op: Some(bollard_buildkit_proto::pb::op::Op::Source(
                bollard_buildkit_proto::pb::SourceOp {
                    identifier: String::from("local://context"),
                    attrs: std::collections::BTreeMap::from([(
                        String::from("local.session"),
                        String::from("caller-session"),
                    )]),
                },
            )),
            ..Default::default()
        };
        let request = DefinitionSolveRequest::new(
            bollard_buildkit_proto::pb::Definition {
                def: vec![operation.encode_to_vec()],
                ..Default::default()
            },
            DefinitionExporter::Local(PathBuf::from("/out")),
        );

        let error = solve_definition(&failing_test_driver(), request)
            .await
            .expect_err("explicit local session is unsupported");
        assert!(matches!(error, GrpcError::InvalidDefinition { .. }));
        assert!(error.to_string().contains("local.session"));
    }

    fn ssh_definition(id: &str, optional: bool) -> bollard_buildkit_proto::pb::Definition {
        let operation = bollard_buildkit_proto::pb::Op {
            op: Some(bollard_buildkit_proto::pb::op::Op::Exec(
                bollard_buildkit_proto::pb::ExecOp {
                    mounts: vec![bollard_buildkit_proto::pb::Mount {
                        mount_type: bollard_buildkit_proto::pb::MountType::Ssh as i32,
                        ssh_opt: Some(bollard_buildkit_proto::pb::SshOpt {
                            id: String::from(id),
                            optional,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )),
            ..Default::default()
        };

        bollard_buildkit_proto::pb::Definition {
            def: vec![operation.encode_to_vec()],
            ..Default::default()
        }
    }

    #[test]
    fn definition_validation_requires_an_agent_only_for_non_optional_ssh_mounts() {
        let registered_ssh = HashMap::new();
        let error = validate_definition(&ssh_definition("deploy", false), &registered_ssh)
            .expect_err("required SSH provider is missing");
        assert!(matches!(error, GrpcError::InvalidDefinition { .. }));
        assert!(error.to_string().contains("non-optional SSH mount"));
        assert!(error.to_string().contains("deploy"));

        validate_definition(&ssh_definition("deploy", true), &registered_ssh)
            .expect("optional SSH provider may be absent");
    }

    #[test]
    fn definition_options_open_and_retain_local_mount_capabilities() {
        let root = tempdir().expect("temporary local mount exists");
        let path = root.path().to_path_buf();
        let options = DefinitionSolveOptionsBuilder::new()
            .local_mount("context", &path)
            .expect("local mount opens")
            .build();

        let mount = options
            .local_mounts
            .get("context")
            .expect("local mount is stored");
        assert_eq!(mount.path, path);
        assert!(mount.root.open_dir(".").is_ok());
    }

    #[test]
    fn local_mount_rejects_empty_missing_and_non_directory_paths() {
        let root = tempdir().expect("temporary local mount exists");
        let file = root.path().join("file");
        std::fs::write(&file, b"not a directory").expect("temporary file is created");

        let empty_name = DefinitionSolveOptionsBuilder::new()
            .local_mount("", root.path())
            .expect_err("empty mount names are rejected");
        assert!(matches!(empty_name, GrpcError::InvalidLocalMount { .. }));

        let missing_path = DefinitionSolveOptionsBuilder::new()
            .local_mount("context", root.path().join("missing"))
            .expect_err("missing mount paths are rejected");
        assert!(matches!(missing_path, GrpcError::InvalidLocalMount { .. }));

        let regular_file = DefinitionSolveOptionsBuilder::new()
            .local_mount("context", &file)
            .expect_err("regular files are rejected as mount roots");
        assert!(matches!(regular_file, GrpcError::InvalidLocalMount { .. }));
    }

    #[test]
    fn definition_options_have_a_bounded_default_timeout() {
        assert_eq!(
            DefinitionSolveOptions::default().timeout,
            Some(DEFAULT_DEFINITION_SOLVE_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn definition_solve_rejects_an_overflowing_timeout() {
        let request = DefinitionSolveRequest::new(
            bollard_buildkit_proto::pb::Definition::default(),
            DefinitionExporter::Local(PathBuf::from("/out")),
        )
        .with_options(
            DefinitionSolveOptionsBuilder::new()
                .timeout(Duration::MAX)
                .build(),
        );

        let error = solve_definition(&failing_test_driver(), request)
            .await
            .expect_err("an overflowing timeout must be rejected");
        assert!(matches!(
            error,
            GrpcError::TonicStatus { err } if err.code() == tonic::Code::InvalidArgument
        ));
    }

    #[tokio::test]
    async fn definition_solve_registers_expected_services() {
        for with_local_mount in [false, true] {
            let root = tempdir().expect("temporary local mount exists");
            let driver = failing_test_driver();
            let service_names = Arc::clone(&driver.service_names);
            let mut options = DefinitionSolveOptionsBuilder::new().enable_ssh(true);
            if with_local_mount {
                options = options
                    .local_mount("context", root.path())
                    .expect("local mount opens");
            }
            let request = DefinitionSolveRequest::new(
                bollard_buildkit_proto::pb::Definition::default(),
                DefinitionExporter::Local(PathBuf::from("/out")),
            )
            .with_options(options.build());

            assert!(solve_definition(&driver, request).await.is_err());
            let names = service_names.lock().unwrap();
            assert!(names.iter().any(|name| name.contains("credentials")));
            assert!(names.iter().any(|name| name.contains("GetSecret")));
            assert!(names.iter().any(|name| name.contains("ForwardAgent")));
            assert!(names.iter().any(|name| name.contains("diffcopy")));
            assert!(!names.iter().any(|name| name.contains("upload")));
            assert_eq!(
                names
                    .iter()
                    .filter(|name| name.as_str() == "/moby.filesync.v1.FileSync/diffcopy")
                    .count(),
                usize::from(with_local_mount)
            );
            assert!(!names
                .iter()
                .any(|name| name == "/moby.filesync.v1.FileSync/TarStream"));
        }
    }

    #[tokio::test]
    async fn execute_solve_tears_down_after_setup_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let result = execute_solve(
            &failing_test_driver(),
            "session",
            SolveRequest::default(),
            Vec::new(),
            teardown(calls.clone(), Some(Status::aborted("teardown failed"))),
            None,
        )
        .await;

        assert_eq!(status_code(result), tonic::Code::Internal);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_solve_preserves_solve_failure_over_teardown_failure() {
        let (address, shutdown_sender, handle) =
            start_test_server(Some(Status::not_found("solve failed"))).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let result = execute_solve(
            &test_driver(address),
            "session",
            SolveRequest::default(),
            Vec::new(),
            teardown(calls.clone(), Some(Status::aborted("teardown failed"))),
            None,
        )
        .await;
        stop_test_server(shutdown_sender, handle).await;

        assert_eq!(status_code(result), tonic::Code::NotFound);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_solve_returns_teardown_failure_after_success() {
        let (address, shutdown_sender, handle) = start_test_server(None).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let result = execute_solve(
            &test_driver(address),
            "session",
            SolveRequest::default(),
            Vec::new(),
            teardown(calls.clone(), Some(Status::aborted("teardown failed"))),
            None,
        )
        .await;
        stop_test_server(shutdown_sender, handle).await;

        assert_eq!(status_code(result), tonic::Code::Aborted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_solve_succeeds_and_tears_down_once() {
        let (address, shutdown_sender, handle) = start_test_server(None).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let result = execute_solve(
            &test_driver(address),
            "session",
            SolveRequest::default(),
            Vec::new(),
            teardown(calls.clone(), None),
            None,
        )
        .await;
        stop_test_server(shutdown_sender, handle).await;

        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn solve_entry_points_use_fresh_session_ids() {
        let (address, shutdown_sender, handle) = start_test_server(None).await;
        let driver = test_driver(address);
        let session_ids = Arc::clone(&driver.session_ids);

        for _ in 0..2 {
            solve(
                &driver,
                "moby",
                HashMap::new(),
                None,
                ImageBuildFrontendOptions::default(),
                ImageBuildLoadInput::Upload(bytes::Bytes::new()),
                None,
                None,
            )
            .await
            .unwrap();
        }

        for _ in 0..2 {
            let request = DefinitionSolveRequest::new(
                bollard_buildkit_proto::pb::Definition::default(),
                DefinitionExporter::Local(PathBuf::from("/out")),
            );
            solve_definition(&driver, request).await.unwrap();
        }

        stop_test_server(shutdown_sender, handle).await;

        let session_ids = session_ids
            .lock()
            .expect("session IDs mutex is not poisoned");
        assert_eq!(session_ids.len(), 4);
        assert_ne!(session_ids[0], session_ids[1]);
        assert_ne!(session_ids[2], session_ids[3]);
        assert!(session_ids[..2]
            .iter()
            .all(|session_id| !session_ids[2..].contains(session_id)));
    }

    #[test]
    fn teardown_guard_drop_survives_runtime_shutdown() {
        let calls = Arc::new(AtomicUsize::new(0));
        let guard = {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                TearDownGuard::new(Box::new(TestTearDown {
                    calls: Arc::clone(&calls),
                    error: None,
                    started: None,
                }))
            })
        };

        drop(guard);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            if calls.load(Ordering::SeqCst) == 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("teardown cleanup did not start after runtime shutdown");
    }

    #[tokio::test]
    async fn teardown_guard_retries_cleanup_cancelled_in_progress() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let guard = TearDownGuard::with_timeout(
            Box::new(BlockingTearDown {
                calls: Arc::clone(&calls),
                started: Arc::clone(&started),
                cancelled: Arc::new(AtomicBool::new(false)),
            }),
            Duration::from_millis(10),
        );
        let task = tokio::spawn(async move {
            let mut guard = guard;
            let _ = guard.tear_down().await;
        });

        tokio::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .expect("initial teardown starts");
        task.abort();
        let _ = task.await;

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if calls.load(Ordering::SeqCst) == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled teardown is retried once");
    }

    #[tokio::test]
    async fn execute_solve_tears_down_after_cancellation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let notification = started.notified();
        let driver = pending_test_driver();
        let result = tokio::time::timeout(
            Duration::from_millis(10),
            execute_solve(
                &driver,
                "session",
                SolveRequest::default(),
                Vec::new(),
                teardown_with_started(calls.clone(), started.clone()),
                None,
            ),
        )
        .await;

        assert!(result.is_err());
        tokio::time::timeout(Duration::from_secs(1), notification)
            .await
            .expect("cancelled solve starts teardown");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_solve_awaits_teardown_after_setup_timeout() {
        let driver = pending_test_driver();
        assert_teardown_timeout_case(&driver, Some(Instant::now() + Duration::from_millis(1)))
            .await;
    }

    #[tokio::test]
    async fn execute_solve_awaits_teardown_after_solve_timeout() {
        let (address, shutdown_sender, handle) = start_pending_solve_server().await;
        let driver = test_driver(address);
        assert_teardown_timeout_case(&driver, Some(Instant::now() + Duration::from_millis(25)))
            .await;
        stop_test_server(shutdown_sender, handle).await;
    }

    #[tokio::test]
    async fn execute_solve_tears_down_after_panic() {
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let notification = started.notified();
        let result = std::panic::AssertUnwindSafe(execute_solve(
            &panicking_test_driver(),
            "session",
            SolveRequest::default(),
            Vec::new(),
            teardown_with_started(calls.clone(), started.clone()),
            None,
        ))
        .catch_unwind()
        .await;

        assert!(result.is_err());
        tokio::time::timeout(Duration::from_secs(1), notification)
            .await
            .expect("panicked solve starts teardown");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
