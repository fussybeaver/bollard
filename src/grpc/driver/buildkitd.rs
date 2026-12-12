use std::pin::Pin;

pub use bollard_buildkit_proto::moby::buildkit::v1::control_client::ControlClient;

use crate::grpc::driver::ImageBuildLoadInput;
use crate::grpc::driver::ImageExporterEnum;
use crate::grpc::driver::{DefinitionSolveResult, ImageBuildFrontendOptions};
use crate::grpc::BuildRef;

use crate::grpc::registry::ImageRegistryOutput;
use crate::grpc::DockerCredentials;

use std::collections::HashMap;
pub use tonic::transport::Endpoint;

use crate::grpc::error::GrpcError;

use super::channel::BuildkitChannel;
use super::{Driver, DriverTearDownHandler};

const DUPLEX_BUF_SIZE: usize = 8 * 1024;

/// BuildkitDaemon is a client for the buildkit daemon.
#[derive(Debug, Clone)]
pub struct BuildkitDaemon {
    uri: Endpoint,
}

impl BuildkitDaemon {
    async fn open_session(
        &self,
        session_id: &str,
        services: Vec<super::GrpcServer>,
        mode: super::SessionMode,
    ) -> Result<super::GrpcHandle, GrpcError> {
        let channel = self.uri.connect().await?;
        let channel = BuildkitChannel::new(channel);

        channel.open_session(session_id, services, mode).await
    }

    /// Stream BuildKit progress while building and exporting an image.
    ///
    /// The build starts when the stream is polled. Set
    /// [`ImageRegistryOutputBuilder::push(true)`](crate::grpc::registry::ImageRegistryOutputBuilder::push)
    /// to publish the image. Consume the stream until the first error or clean EOF.
    /// A successful stream emits one [`SolveEvent::Done`](super::SolveEvent::Done)
    /// after all progress events and configured teardown, followed by EOF.
    /// Dropping the stream requests cancellation and session closure.
    /// The standalone daemon and its state remain available for other builds.
    /// An image already pushed to a registry remains there.
    pub fn registry_with_progress<'a>(
        &'a self,
        output: ImageRegistryOutput,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&'a str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> impl futures_core::Stream<Item = Result<super::SolveEvent, GrpcError>> + Send + 'a {
        super::registry_with_progress(
            self,
            move |session_id, services| async move {
                self.open_session(&session_id, services, super::SessionMode::Cancellable)
                    .await
            },
            output,
            frontend_opts,
            load_input,
            credentials,
            build_ref,
        )
    }

    /// Create a [`BuildkitDaemon`] driver instance.
    pub fn new(uri: Endpoint) -> Self {
        Self { uri }
    }
}

impl Driver for BuildkitDaemon {
    async fn grpc_handle(
        &self,
        session_id: &str,
        services: Vec<super::GrpcServer>,
    ) -> Result<super::GrpcHandle, GrpcError> {
        self.open_session(session_id, services, super::SessionMode::Direct)
            .await
    }

    fn begin_solve(&self) -> Result<Box<dyn DriverTearDownHandler>, GrpcError> {
        Ok(Box::new(BuildkitDaemonTearDownHandler {}))
    }
}

struct BuildkitDaemonTearDownHandler {}

impl DriverTearDownHandler for BuildkitDaemonTearDownHandler {
    fn tear_down(
        &self,
    ) -> Pin<Box<dyn futures_core::Future<Output = Result<(), GrpcError>> + Send + 'static>> {
        Box::pin(futures_util::future::ok(()))
    }
}

impl super::Build for BuildkitDaemon {
    async fn docker_build(
        &self,
        name: &str,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError> {
        let mut exporter_attrs = HashMap::new();
        exporter_attrs.insert(String::from("type"), String::from("docker"));
        exporter_attrs.insert(String::from("name"), String::from(name));
        super::solve(
            self,
            "moby",
            exporter_attrs,
            None,
            frontend_opts,
            load_input,
            credentials,
            build_ref,
        )
        .await
    }
}

impl super::Export for BuildkitDaemon {
    async fn export(
        &self,
        exporter_request: ImageExporterEnum,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError> {
        let (exporter, exporter_attrs, path) = match exporter_request {
            ImageExporterEnum::OCI(request) => ("oci", request.output.into_map(), request.path),
            ImageExporterEnum::Docker(request) => {
                ("docker", request.output.into_map(), request.path)
            }
        };
        super::solve(
            self,
            exporter,
            exporter_attrs,
            Some(path),
            frontend_opts,
            load_input,
            credentials,
            build_ref,
        )
        .await
    }
}

impl super::Image for BuildkitDaemon {
    async fn registry(
        &self,
        output: ImageRegistryOutput,
        frontend_opts: ImageBuildFrontendOptions,
        load_input: ImageBuildLoadInput,
        credentials: Option<HashMap<&str, DockerCredentials>>,
        build_ref: Option<BuildRef>,
    ) -> Result<(), GrpcError> {
        let exporter = "image";
        let exporter_attrs = output.into_map();
        super::solve(
            self,
            exporter,
            exporter_attrs,
            None,
            frontend_opts,
            load_input,
            credentials,
            build_ref,
        )
        .await
    }
}

impl super::SolveDefinition for BuildkitDaemon {
    async fn solve_definition(
        &self,
        request: super::DefinitionSolveRequest,
    ) -> Result<DefinitionSolveResult, GrpcError> {
        super::solve_definition(self, request).await
    }
}

impl super::private::SolveDefinitionSealed for BuildkitDaemon {}
