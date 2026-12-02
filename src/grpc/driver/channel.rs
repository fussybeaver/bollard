#![cfg(feature = "buildkit_providerless")]

use std::pin::Pin;

use bollard_buildkit_proto::{
    health::health_server::HealthServer, moby::buildkit::v1::control_client::ControlClient,
};
use futures_core::Future;
use futures_util::TryStreamExt;
use log::{error, trace};

use tonic::transport::Channel;

use crate::grpc::{
    io::{into_async_read::IntoAsyncRead, reader_stream::ReaderStream, GrpcTransport},
    HealthServerImpl,
};

use crate::grpc::error::GrpcError;

use super::{DriverInterceptor, SessionBridge, SessionMode};

const DUPLEX_BUF_SIZE: usize = 8 * 1024;

#[derive(Debug, Clone)]
/// The Buildkit Channel driver opens uses an existing [`tonic::transport::Channel`] to communicate
/// with the Buildkit Daemon.
pub struct BuildkitChannel {
    channel: Channel,
}

impl BuildkitChannel {
    /// Create a [`BuildkitChannel`] driver instance.
    pub fn new(channel: Channel) -> Self {
        Self { channel }
    }

    pub(super) async fn open_session(
        &self,
        session_id: &str,
        services: Vec<crate::grpc::GrpcServer>,
        mode: SessionMode,
    ) -> Result<super::GrpcHandle, crate::grpc::error::GrpcError> {
        let metadata_grpc_method: Vec<String> = services.iter().flat_map(|s| s.names()).collect();

        let interceptor = DriverInterceptor {
            session_id: String::from(session_id),
            metadata_grpc_method,
            build_ref: None,
        };

        // A throwaway client drives the session-opening call; `GrpcHandle::new`
        // then builds the handle's own client from the same channel and interceptor.
        let mut session_client =
            ControlClient::with_interceptor(self.channel.clone(), interceptor.clone());

        let (asyncwriter, asyncreader) = tokio::io::duplex(DUPLEX_BUF_SIZE);
        let streamreader = ReaderStream::new(asyncreader);
        let stream = session_client.session(streamreader).await?;
        let stream = stream.into_inner().map_err(std::io::Error::other);

        let asyncreader = IntoAsyncRead::new(stream);
        let transport = GrpcTransport {
            read: Box::pin(asyncreader),
            write: Box::pin(asyncwriter),
        };

        let (transport, bridge) = match mode {
            SessionMode::Direct => (transport, None),
            SessionMode::Cancellable => {
                let (provider_io, mut bridge_io) = tokio::io::duplex(DUPLEX_BUF_SIZE);
                let (provider_read, provider_write) = tokio::io::split(provider_io);
                let mut transport = transport;
                let bridge = SessionBridge(tokio::spawn(async move {
                    tokio::io::copy_bidirectional(&mut bridge_io, &mut transport).await
                }));
                let provider_transport = GrpcTransport {
                    read: Box::pin(provider_read),
                    write: Box::pin(provider_write),
                };
                (provider_transport, Some(bridge))
            }
        };

        tokio::spawn(async {
            let health = HealthServer::new(HealthServerImpl::new());
            let mut builder = tonic::transport::Server::builder();
            let mut router = builder.add_service(health);
            for service in services {
                router = service.append(router);
            }
            trace!("router: {:#?}", router);
            if let Err(e) = router
                .serve_with_incoming(futures_util::stream::iter(vec![Ok::<
                    _,
                    tonic::transport::Error,
                >(
                    transport
                )]))
                .await
            {
                error!("Failed to serve grpc connection: {}", e)
            }
        });

        let mut handle = super::GrpcHandle::new(self.channel.clone(), interceptor);
        handle.session_bridge = bridge;
        Ok(handle)
    }
}

impl super::Driver for BuildkitChannel {
    async fn grpc_handle(
        &self,
        session_id: &str,
        services: Vec<crate::grpc::GrpcServer>,
    ) -> Result<super::GrpcHandle, GrpcError> {
        self.open_session(session_id, services, SessionMode::Direct)
            .await
    }

    fn begin_solve(&self) -> Result<Box<dyn super::DriverTearDownHandler>, GrpcError> {
        // Teardown is handled by the caller
        Ok(Box::new(NoOpDriverTearDownHandler))
    }
}

#[derive(Debug, Clone, Copy)]
struct NoOpDriverTearDownHandler;

impl super::DriverTearDownHandler for NoOpDriverTearDownHandler {
    fn tear_down(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), crate::grpc::error::GrpcError>> + Send + 'static>>
    {
        Box::pin(async { Ok(()) })
    }
}
