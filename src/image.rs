//! Image API: creating, manipulating and pushing docker images

#[cfg(feature = "buildkit_providerless")]
use bollard_buildkit_proto::moby::filesync::packet::file_send_server::FileSendServer as FileSendPacketServer;
use bytes::Bytes;
use futures_core::Stream;
#[cfg(feature = "buildkit_providerless")]
use futures_util::future::{Either, FutureExt};
#[cfg(feature = "buildkit_providerless")]
use futures_util::stream;
use futures_util::stream::StreamExt;
use http::header::CONTENT_TYPE;
use http::request::Builder;
use http_body_util::Full;
use hyper::Method;

use std::collections::HashMap;

use super::Docker;
use crate::auth::{DockerCredentials, DockerCredentialsHeader};
use crate::docker::{body_try_stream, BodyType};
use crate::errors::Error;
use crate::models::*;
use crate::uri::{escape_reference, reject_unsupported_query_list};

enum ImageBuildBuildkitEither {
    #[allow(dead_code)]
    Left(Option<HashMap<String, DockerCredentials>>),
    Right(Option<HashMap<String, DockerCredentials>>),
}

impl Docker {
    /// ---
    ///
    /// # List Images
    ///
    /// Returns a list of images on the server. Note that it uses a different, smaller
    /// representation of an image than inspecting a single image
    ///
    /// # Arguments
    ///
    ///  - An optional [List Images Options](crate::query_parameters::ListImagesOptions) struct.
    ///
    /// # Returns
    ///
    ///  - Vector of [API Images](ImageSummary), wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::ListImagesOptionsBuilder;
    ///
    /// use std::collections::HashMap;
    ///
    /// let mut filters = HashMap::new();
    /// filters.insert("dangling", vec!["true"]);
    ///
    /// let options = ListImagesOptionsBuilder::default()
    ///     .all(true)
    ///     .filters(&filters)
    ///     .build();
    ///
    /// docker.list_images(Some(options));
    /// ```
    pub async fn list_images(
        &self,
        options: Option<impl Into<crate::query_parameters::ListImagesOptions>>,
    ) -> Result<Vec<ImageSummary>, Error> {
        let url = "/images/json";

        let req = self.build_request(
            url,
            Builder::new().method(Method::GET),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Create Image
    ///
    /// Create an image by either pulling it from a registry or importing it.
    ///
    /// # Arguments
    ///
    ///  - An optional [Create Image Options](crate::query_parameters::CreateImageOptions) struct.
    ///  - An optional request body consisting of a tar or tar.gz archive, or a stream
    ///    containing the root file system for the image. If this argument is used,
    ///    the value of the `from_src` option must be "-".
    ///
    /// # Returns
    ///
    ///  - [Create Image Info](CreateImageInfo), wrapped in an asynchronous
    ///    Stream.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::CreateImageOptionsBuilder;
    ///
    /// let options = CreateImageOptionsBuilder::default()
    ///     .from_image("hello-world")
    ///     .build();
    ///
    /// docker.create_image(Some(options), None, None);
    ///
    /// // do some other work while the image is pulled from the docker hub...
    /// ```
    ///
    /// # Unsupported
    ///
    ///  - Import from tarball
    ///
    pub fn create_image(
        &self,
        options: Option<impl Into<crate::query_parameters::CreateImageOptions>>,
        root_fs: Option<BodyType>,
        credentials: Option<DockerCredentials>,
    ) -> impl Stream<Item = Result<CreateImageInfo, Error>> {
        let url = "/images/create";

        let req = self.build_request_with_registry_auth(
            url,
            Builder::new().method(Method::POST),
            options.map(Into::into),
            Ok(root_fs.unwrap_or(BodyType::Left(Full::new(Bytes::new())))),
            DockerCredentialsHeader::Auth(credentials),
        );

        self.process_into_stream(req).boxed().map(|res| {
            if let Ok(CreateImageInfo {
                error_detail:
                    Some(ErrorDetail {
                        message: Some(error),
                        ..
                    }),
                ..
            }) = res
            {
                Err(Error::DockerStreamError { error })
            } else {
                res
            }
        })
    }

    /// ---
    ///
    /// # Inspect Image
    ///
    /// Return low-level information about an image.
    ///
    /// # Arguments
    ///
    /// - Image name as a string slice.
    /// - An optional [Inspect Image Options](crate::query_parameters::InspectImageOptions) struct.
    ///
    /// # Returns
    ///
    ///  - [ImageInspect](ImageInspect), wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::InspectImageOptionsBuilder;
    ///
    /// let options = InspectImageOptionsBuilder::default()
    ///     .platform(r#"{"os":"linux","architecture":"arm64"}"#)
    ///     .build();
    ///
    /// docker.inspect_image("hello-world", Some(options));
    /// ```
    pub async fn inspect_image(
        &self,
        image_name: &str,
        options: Option<impl Into<crate::query_parameters::InspectImageOptions>>,
    ) -> Result<ImageInspect, Error> {
        let url = format!("/images/{}/json", escape_reference(image_name));

        let req = self.build_request(
            &url,
            Builder::new().method(Method::GET),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Inspect an Image by contacting the registry
    ///
    /// Return image digest and platform information by contacting the registry
    ///
    /// # Arguments
    ///
    /// - Image name as a string slice.
    ///
    /// # Returns
    ///
    /// - [DistributionInspect](DistributionInspect), wrapped in a Future
    ///
    /// # Examples
    /// ```rust
    /// use bollard::Docker;
    /// let docker = Docker::connect_with_http_defaults().unwrap();
    /// docker.inspect_registry_image("ubuntu:jammy", None);
    /// ```
    pub async fn inspect_registry_image(
        &self,
        image_name: &str,
        credentials: Option<DockerCredentials>,
    ) -> Result<DistributionInspect, Error> {
        let url = format!("/distribution/{}/json", escape_reference(image_name));

        let req = self.build_request_with_registry_auth(
            &url,
            Builder::new().method(Method::GET),
            None::<String>,
            Ok(BodyType::Left(Full::new(Bytes::new()))),
            DockerCredentialsHeader::Auth(credentials),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Prune Images
    ///
    /// Delete unused images.
    ///
    /// # Arguments
    ///
    /// - An optional [Prune Images Options](crate::query_parameters::PruneImagesOptions) struct.
    ///
    /// # Returns
    ///
    ///  - a [Prune Image Response](ImagePruneResponse), wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::PruneImagesOptionsBuilder;
    ///
    /// use std::collections::HashMap;
    ///
    /// let mut filters = HashMap::new();
    /// filters.insert("until", vec!["10m"]);
    ///
    /// let options = PruneImagesOptionsBuilder::default()
    ///     .filters(&filters)
    ///     .build();
    ///
    /// docker.prune_images(Some(options));
    /// ```
    pub async fn prune_images(
        &self,
        options: Option<impl Into<crate::query_parameters::PruneImagesOptions>>,
    ) -> Result<ImagePruneResponse, Error> {
        let url = "/images/prune";

        let req = self.build_request(
            url,
            Builder::new().method(Method::POST),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Image History
    ///
    /// Return parent layers of an image.
    ///
    /// # Arguments
    ///
    ///  - Image name as a string slice.
    ///
    /// # Returns
    ///
    ///  - Vector of [History Response Item](ImageHistoryResponseItem), wrapped in a
    ///    Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    ///
    /// docker.image_history("hello-world");
    /// ```
    pub async fn image_history(
        &self,
        image_name: &str,
    ) -> Result<Vec<ImageHistoryResponseItem>, Error> {
        let url = format!("/images/{}/history", escape_reference(image_name));

        let req = self.build_request(
            &url,
            Builder::new().method(Method::GET),
            None::<String>,
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Search Images
    ///
    /// Search for an image on Docker Hub.
    ///
    /// # Arguments
    ///
    ///  - [Search Image Options](crate::query_parameters::SearchImagesOptions) struct.
    ///
    /// # Returns
    ///
    ///  - Vector of [Image Search Response Item](ImageSearchResponseItem) results, wrapped in a
    ///    Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::SearchImagesOptionsBuilder;
    ///
    /// use std::collections::HashMap;
    ///
    /// let mut filters = HashMap::new();
    /// filters.insert("until", vec!["10m"]);
    ///
    /// let search_options = SearchImagesOptionsBuilder::default()
    ///     .term("hello-world")
    ///     .filters(&filters)
    ///     .build();
    ///
    /// docker.search_images(search_options);
    /// ```
    pub async fn search_images(
        &self,
        options: impl Into<crate::query_parameters::SearchImagesOptions>,
    ) -> Result<Vec<ImageSearchResponseItem>, Error> {
        let url = "/images/search";

        let req = self.build_request(
            url,
            Builder::new().method(Method::GET),
            Some(options.into()),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Remove Image
    ///
    /// Remove an image, along with any untagged parent images that were referenced by that image.
    ///
    /// # Arguments
    ///
    ///  - Image name as a string slice.
    ///  - An optional [Remove Image Options](crate::query_parameters::RemoveImageOptions) struct.
    ///
    /// # Returns
    ///
    ///  - Vector of [Image Delete Response Item](ImageDeleteResponseItem), wrapped in a
    ///    Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::RemoveImageOptionsBuilder;
    ///
    /// let remove_options = RemoveImageOptionsBuilder::default()
    ///     .force(true)
    ///     .build();
    ///
    /// docker.remove_image("hello-world", Some(remove_options), None);
    /// ```
    pub async fn remove_image(
        &self,
        image_name: &str,
        options: Option<impl Into<crate::query_parameters::RemoveImageOptions>>,
        credentials: Option<DockerCredentials>,
    ) -> Result<Vec<ImageDeleteResponseItem>, Error> {
        let url = format!("/images/{}", escape_reference(image_name));

        let options = options.map(Into::into);
        let payload = reject_unsupported_query_list(
            options
                .as_ref()
                .is_some_and(|options| options.platforms.is_some()),
        )
        .map(|()| BodyType::Left(Full::new(Bytes::new())));

        let req = self.build_request_with_registry_auth(
            &url,
            Builder::new().method(Method::DELETE),
            options,
            payload,
            DockerCredentialsHeader::Auth(credentials),
        );
        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Tag Image
    ///
    /// Tag an image so that it becomes part of a repository.
    ///
    /// # Arguments
    ///
    ///  - Image name as a string slice.
    ///  - Optional [Tag Image Options](crate::query_parameters::TagImageOptions) struct.
    ///
    /// # Returns
    ///
    ///  - unit type `()`, wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::TagImageOptionsBuilder;
    ///
    /// let tag_options = TagImageOptionsBuilder::default()
    ///     .tag("v1.0.1")
    ///     .build();
    ///
    /// docker.tag_image("hello-world", Some(tag_options));
    /// ```
    pub async fn tag_image(
        &self,
        image_name: &str,
        options: Option<impl Into<crate::query_parameters::TagImageOptions>>,
    ) -> Result<(), Error> {
        let url = format!("/images/{}/tag", escape_reference(image_name));

        let req = self.build_request(
            &url,
            Builder::new().method(Method::POST),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_unit(req).await
    }

    /// ---
    ///
    /// # Push Image
    ///
    /// Push an image to a registry.
    ///
    /// # Arguments
    ///
    ///  - Image name as a string slice.
    ///  - Optional [Push Image Options](crate::query_parameters::PushImageOptions) struct.
    ///  - Optional [Docker Credentials](DockerCredentials) struct.
    ///
    /// # Returns
    ///
    ///  - unit type `()`, wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::auth::DockerCredentials;
    /// use bollard::query_parameters::PushImageOptionsBuilder;
    ///
    /// let push_options = PushImageOptionsBuilder::default()
    ///     .tag("v1.0.1")
    ///     .build();
    ///
    /// let credentials = Some(DockerCredentials {
    ///     username: Some("Jack".to_string()),
    ///     password: Some("myverysecretpassword".to_string()),
    ///     ..Default::default()
    /// });
    ///
    /// docker.push_image("hello-world", Some(push_options), credentials);
    /// ```
    pub fn push_image(
        &self,
        image_name: &str,
        options: Option<impl Into<crate::query_parameters::PushImageOptions>>,
        credentials: Option<DockerCredentials>,
    ) -> impl Stream<Item = Result<PushImageInfo, Error>> {
        let url = format!("/images/{}/push", escape_reference(image_name));

        let req = self.build_request_with_registry_auth(
            &url,
            Builder::new()
                .method(Method::POST)
                .header(CONTENT_TYPE, "application/json"),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
            DockerCredentialsHeader::Auth(Some(credentials.unwrap_or_default())),
        );

        self.process_into_stream(req).boxed().map(|res| {
            if let Ok(PushImageInfo {
                error_detail:
                    Some(ErrorDetail {
                        message: Some(error),
                        ..
                    }),
                ..
            }) = res
            {
                Err(Error::DockerStreamError { error })
            } else {
                res
            }
        })
    }

    /// ---
    ///
    /// # Commit Container
    ///
    /// Create a new image from a container.
    ///
    /// # Arguments
    ///
    ///  - [Commit Container Options](crate::query_parameters::CommitContainerOptions) struct.
    ///  - Container [Config](Config) struct.
    ///
    /// # Returns
    ///
    ///  - [Commit](Commit), wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::CommitContainerOptionsBuilder;
    /// use bollard::models::ContainerConfig;
    ///
    /// let options = CommitContainerOptionsBuilder::default()
    ///     .container("my-running-container")
    ///     .pause(true)
    ///     .build();
    ///
    /// let config = ContainerConfig {
    ///     ..Default::default()
    /// };
    ///
    /// docker.commit_container(options, config);
    /// ```
    pub async fn commit_container(
        &self,
        options: impl Into<crate::query_parameters::CommitContainerOptions>,
        config: impl Into<ContainerConfig>,
    ) -> Result<IdResponse, Error> {
        let url = "/commit";

        let req = self.build_request(
            url,
            Builder::new().method(Method::POST),
            Some(options.into()),
            Docker::serialize_payload(Some(config.into())),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Build Image
    ///
    /// Build an image from a tar archive with a `Dockerfile` in it.
    ///
    /// The `Dockerfile` specifies how the image is built from the tar archive. It is typically in
    /// the archive's root, but can be at a different path or have a different name by specifying
    /// the `dockerfile` parameter.
    ///
    /// By default, the call to build specifies using BuilderV1, the first generation builder in docker daemon.
    ///
    /// # Arguments
    ///
    ///  - [Build Image Options](crate::query_parameters::BuildImageOptions) struct.
    ///  - Optional [Docker Credentials](DockerCredentials) struct.
    ///  - Tar archive compressed with one of the following algorithms: identity (no compression),
    ///    gzip, bzip2, xz. Optional [Hyper Body](hyper::body::Body).
    ///
    /// # Returns
    ///
    ///  - [Create Image Info](CreateImageInfo), wrapped in an asynchronous
    ///    Stream.
    ///
    /// # Examples
    ///
    /// Sending a tarball:
    ///
    /// ```rust,no_run
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::BuildImageOptionsBuilder;
    /// use bollard::body_full;
    ///
    /// use std::fs::File;
    /// use std::io::Read;
    ///
    /// let options = BuildImageOptionsBuilder::default()
    ///     .dockerfile("Dockerfile")
    ///     .t("my-image")
    ///     .rm(true)
    ///     .build();
    ///
    /// let mut file = File::open("tarball.tar.gz").unwrap();
    /// let mut contents = Vec::new();
    /// file.read_to_end(&mut contents).unwrap();
    ///
    /// docker.build_image(options, None, Some(body_full(contents.into())));
    /// ```
    ///
    /// Sending a stream:
    ///
    /// ```rust,no_run
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::BuildImageOptionsBuilder;
    /// use bollard::body_stream;
    ///
    /// use std::fs::File;
    /// use std::io::Read;
    ///
    /// let options = BuildImageOptionsBuilder::default()
    ///     .dockerfile("Dockerfile")
    ///     .t("my-image")
    ///     .rm(true)
    ///     .build();
    ///
    /// # let mut file = File::open("tarball.tar.gz").unwrap();
    /// # let mut contents = Vec::new();
    /// # file.read_to_end(&mut contents).unwrap();
    /// # let payload = Box::new(contents).leak();
    /// # let payload = payload.chunks(32);
    /// # let stream = futures_util::stream::iter(payload.map(bytes::Bytes::from));
    ///
    /// docker.build_image(options, None, Some(body_stream(stream)));
    /// ```
    pub fn build_image(
        &self,
        options: impl Into<crate::query_parameters::BuildImageOptions>,
        credentials: Option<HashMap<String, DockerCredentials>>,
        tar: Option<BodyType>,
    ) -> impl Stream<Item = Result<BuildInfo, Error>> + '_ {
        #[cfg(feature = "buildkit_providerless")]
        return self.build_image_impl(options, credentials, tar, Default::default());
        #[cfg(not(feature = "buildkit_providerless"))]
        self.build_image_impl(options, credentials, tar)
    }

    /// ---
    ///
    /// # Build Image with session providers
    ///
    /// [`Docker::build_image`], additionally registering session provider services —
    /// the client-side services BuildKit calls back over the build's session to serve
    /// a Dockerfile's `RUN --mount=type=secret` and `RUN --mount=type=ssh`
    /// instructions. Only meaningful for a build issued with
    /// [`BuilderVersion::BuilderBuildKit`](crate::query_parameters::BuilderVersion)
    /// and a `session` id, since only such a build has a session for the daemon to
    /// call back over.
    ///
    /// # Arguments
    ///
    ///  - [Build Image Options](crate::query_parameters::BuildImageOptions) struct.
    ///  - Optional [Docker Credentials](DockerCredentials) hashmap, keyed by registry.
    ///  - Optional tarball body (see [`Docker::build_image`]).
    ///  - [Session Providers](crate::grpc::build::ImageBuildSessionProviders) — the
    ///    secret sources and/or ssh-agent forwarding to serve during the build.
    ///
    /// # Returns
    ///
    ///  - [Build Info](BuildInfo), wrapped in an asynchronous Stream.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::{BuildImageOptionsBuilder, BuilderVersion};
    /// use bollard::grpc::build::{ImageBuildSessionProviders, SecretSource};
    /// use bollard::body_full;
    ///
    /// let options = BuildImageOptionsBuilder::default()
    ///     .dockerfile("Dockerfile")
    ///     .t("my-image")
    ///     .version(BuilderVersion::BuilderBuildKit)
    ///     .session("my-session-id")
    ///     .build();
    ///
    /// let providers = ImageBuildSessionProviders::default()
    ///     .set_secret("token", &SecretSource::Env(String::from("MY_TOKEN")));
    ///
    /// # let contents = Vec::new();
    /// docker.build_image_with_session_providers(options, None, Some(body_full(contents.into())), providers);
    /// ```
    #[cfg(feature = "buildkit_providerless")]
    pub fn build_image_with_session_providers(
        &self,
        options: impl Into<crate::query_parameters::BuildImageOptions>,
        credentials: Option<HashMap<String, DockerCredentials>>,
        tar: Option<BodyType>,
        providers: crate::grpc::build::ImageBuildSessionProviders,
    ) -> impl Stream<Item = Result<BuildInfo, Error>> + '_ {
        self.build_image_impl(options, credentials, tar, providers)
    }

    fn build_image_impl(
        &self,
        options: impl Into<crate::query_parameters::BuildImageOptions>,
        credentials: Option<HashMap<String, DockerCredentials>>,
        tar: Option<BodyType>,
        #[cfg(feature = "buildkit_providerless")]
        providers: crate::grpc::build::ImageBuildSessionProviders,
    ) -> impl Stream<Item = Result<BuildInfo, Error>> + '_ {
        let url = "/build";
        let options = options.into();

        // Session providers are served over a BuildKit build's session; a
        // classic (non-BuildKit) build has no session to call back over, so
        // silently dropping them would be worse than refusing the build.
        #[cfg(feature = "buildkit_providerless")]
        if !providers.is_empty()
            && options.version != crate::query_parameters::BuilderVersion::BuilderBuildKit
        {
            return stream::once(futures_util::future::err(
                Error::MissingVersionBuildkitError {},
            ))
            .boxed();
        }

        match (
            if cfg!(feature = "buildkit_providerless")
                && options.version == crate::query_parameters::BuilderVersion::BuilderBuildKit
            {
                ImageBuildBuildkitEither::Left(credentials)
            } else {
                ImageBuildBuildkitEither::Right(credentials)
            },
            &options,
        ) {
            #[cfg(feature = "buildkit_providerless")]
            (
                ImageBuildBuildkitEither::Left(creds),
                crate::query_parameters::BuildImageOptions {
                    session: Some(sess),
                    ..
                },
            ) => {
                let session_id = String::clone(sess);
                let outputs = options.outputs.clone();

                let req = self.build_request(
                    url,
                    Builder::new()
                        .method(Method::POST)
                        .header(CONTENT_TYPE, "application/x-tar"),
                    Some(options),
                    Ok(tar.unwrap()),
                );

                let session = stream::once(
                    self.start_session(session_id, creds, outputs, providers)
                        .map(|res| match res {
                            Ok(()) => Either::Right(()),
                            // Surface a session failure into the build stream
                            // rather than dropping it — otherwise the build
                            // just stalls or fails opaquely when a secret/ssh
                            // provider can't be served.
                            Err(err) => Either::Left(Err(Error::SessionBuildkitError {
                                err: Box::new(err),
                            })),
                        })
                        .fuse(),
                );

                let stream = self.process_into_stream::<BuildInfo>(req).map(Either::Left);

                stream::select(stream, session)
                    .filter_map(|either| async move {
                        match either {
                            Either::Left(data) => Some(data),
                            _ => None,
                        }
                    })
                    .boxed()
            }
            #[cfg(feature = "buildkit_providerless")]
            (
                ImageBuildBuildkitEither::Left(_),
                crate::query_parameters::BuildImageOptions { session: None, .. },
            ) => stream::once(futures_util::future::err(
                Error::MissingSessionBuildkitError {},
            ))
            .boxed(),
            #[cfg(not(feature = "buildkit_providerless"))]
            (ImageBuildBuildkitEither::Left(_), _) => unimplemented!(
                "a buildkit enabled build without the 'buildkit_providerless' feature should not be possible"
            ),
            (ImageBuildBuildkitEither::Right(creds), _) => {
                let req = self.build_request_with_registry_auth(
                    url,
                    Builder::new()
                        .method(Method::POST)
                        .header(CONTENT_TYPE, "application/x-tar"),
                    Some(options),
                    Ok(tar.unwrap()),
                    DockerCredentialsHeader::Config(creds),
                );

                self.process_into_stream(req).boxed()
            }
        }
        .map(|res| {
            if let Ok(BuildInfo {
                error_detail: Some(ErrorDetail { message: Some(error), .. }), ..
            }) = res
            {
                Err(Error::DockerStreamError { error })
            } else {
                res
            }
        })
        .boxed()
    }

    #[cfg(feature = "buildkit_providerless")]
    async fn start_session(
        &self,
        id: String,
        credentials: Option<HashMap<String, DockerCredentials>>,
        outputs: Option<crate::query_parameters::ImageBuildOutput>,
        providers: crate::grpc::build::ImageBuildSessionProviders,
    ) -> Result<(), crate::grpc::error::GrpcError> {
        let driver = crate::grpc::driver::moby::Moby::new(self);

        let mut auth_provider = crate::grpc::AuthProvider::new();
        if let Some(creds) = credentials {
            for (host, docker_credentials) in creds {
                auth_provider.set_docker_credentials(&host, docker_credentials);
            }
        }

        let auth =
            bollard_buildkit_proto::moby::filesync::v1::auth_server::AuthServer::new(auth_provider);

        let mut services = match outputs {
            Some(crate::query_parameters::ImageBuildOutput::Tar(path)) => {
                let filesend_impl =
                    crate::grpc::FileSendImpl::new(std::path::PathBuf::from(path).as_path());
                let filesend =
                    bollard_buildkit_proto::moby::filesync::v1::file_send_server::FileSendServer::new(
                        filesend_impl,
                    );
                vec![crate::grpc::GrpcServer::FileSend(filesend)]
            }
            Some(crate::query_parameters::ImageBuildOutput::Local(path)) => {
                let filesendpacket_impl =
                    crate::grpc::FileSendPacketImpl::new(std::path::PathBuf::from(path).as_path());
                let filesendpacket = FileSendPacketServer::new(filesendpacket_impl);
                vec![crate::grpc::GrpcServer::FileSendPacket(filesendpacket)]
            }
            None => vec![],
        };

        services.push(crate::grpc::GrpcServer::Auth(auth));

        if !providers.secrets.is_empty() {
            let secret_provider = crate::grpc::SecretProvider::new(providers.secrets);
            let secret = bollard_buildkit_proto::moby::buildkit::secrets::v1::secrets_server::SecretsServer::new(secret_provider)
                .max_decoding_message_size(crate::grpc::driver::DEFAULT_MAX_RECV_MSG_SIZE)
                .max_encoding_message_size(crate::grpc::driver::DEFAULT_MAX_SEND_MSG_SIZE);
            services.push(crate::grpc::GrpcServer::Secrets(secret));
        }

        if !providers.ssh.is_empty() {
            let ssh_provider = crate::grpc::SshProvider::new(providers.ssh);
            let ssh = bollard_buildkit_proto::moby::sshforward::v1::ssh_server::SshServer::new(
                ssh_provider,
            )
            .max_decoding_message_size(crate::grpc::driver::DEFAULT_MAX_RECV_MSG_SIZE)
            .max_encoding_message_size(crate::grpc::driver::DEFAULT_MAX_SEND_MSG_SIZE);
            services.push(crate::grpc::GrpcServer::Ssh(ssh));
        }

        crate::grpc::driver::Driver::grpc_handle(&driver, &id, services).await?;

        Ok(())
    }

    /// ---
    ///
    /// # Prune Build
    ///
    /// Delete contents of the build cache
    ///
    /// # Arguments
    ///
    /// - An optional [Prune Build Options](crate::query_parameters::PruneBuildOptions) struct.
    ///
    /// # Returns
    ///
    ///  - a [Prune Build Response](BuildPruneResponse), wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::PruneBuildOptionsBuilder;
    ///
    /// use std::collections::HashMap;
    ///
    /// let mut filters = HashMap::new();
    /// filters.insert("until", vec!["10m"]);
    ///
    /// let options = PruneBuildOptionsBuilder::default()
    ///     .filters(&filters)
    ///     .build();
    ///
    /// docker.prune_build(Some(options));
    /// ```
    pub async fn prune_build(
        &self,
        options: Option<impl Into<crate::query_parameters::PruneBuildOptions>>,
    ) -> Result<BuildPruneResponse, Error> {
        let url = "/build/prune";

        let req = self.build_request(
            url,
            Builder::new().method(Method::POST),
            options.map(Into::into),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_value(req).await
    }

    /// ---
    ///
    /// # Cancel Build
    ///
    /// Cancel a BuildKit build started with a build ID, set through
    /// [`buildid`](crate::query_parameters::BuildImageOptionsBuilder::buildid). The Docker engine
    /// returns success for an unknown or already-finished build ID.
    ///
    /// # Arguments
    ///
    ///  - The build ID passed to [`build_image`](Docker::build_image).
    ///
    /// # Returns
    ///
    ///  - unit type `()`, wrapped in a Future.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// docker.cancel_build("my-build-id");
    /// ```
    #[cfg(feature = "buildkit_providerless")]
    pub async fn cancel_build(&self, id: &str) -> Result<(), Error> {
        let url = "/build/cancel";

        let req = self.build_request(
            url,
            Builder::new().method(Method::POST),
            Some([("id", id)]),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );

        self.process_into_unit(req).await
    }

    /// ---
    ///
    /// # Export Image
    ///
    /// Get a tarball containing all images and metadata for a repository.
    ///
    /// The root of the resulting tar file will contain the file "manifest.json". If the export is
    /// of an image repository, rather than a single image, there will also be a `repositories` file
    /// with a JSON description of the exported image repositories.
    /// Additionally, each layer of all exported images will have a sub directory in the archive
    /// containing the filesystem of the layer.
    ///
    /// See the [Docker API documentation](https://docs.docker.com/reference/api/engine/version/latest/#operation/ImageGet)
    /// for more information.
    /// # Arguments
    /// - The `image_name` string referring to an individual image and tag (e.g. alpine:latest)
    /// - An optional [Export Image Options](crate::query_parameters::ExportImageOptions) struct.
    ///
    /// # Returns
    ///  - An uncompressed TAR archive
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::ExportImageOptionsBuilder;
    ///
    /// let options = ExportImageOptionsBuilder::default()
    ///     .platform(vec![r#"{"os":"linux","architecture":"amd64"}"#.to_string()])
    ///     .build();
    ///
    /// docker.export_image("hello-world", Some(options));
    /// ```
    pub fn export_image(
        &self,
        image_name: &str,
        options: Option<impl Into<crate::query_parameters::ExportImageOptions>>,
    ) -> impl Stream<Item = Result<Bytes, Error>> {
        let url = format!("/images/{}/get", escape_reference(image_name));
        // `platform` is a repeated query parameter, which the options struct can't serialize
        let query: Vec<_> = options
            .and_then(|options| options.into().platform)
            .unwrap_or_default()
            .into_iter()
            .map(|platform| ("platform", platform))
            .collect();
        let req = self.build_request(
            &url,
            Builder::new()
                .method(Method::GET)
                .header(CONTENT_TYPE, "application/json"),
            (!query.is_empty()).then_some(query),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );
        self.process_into_body(req)
    }

    /// ---
    ///
    /// # Export Images
    ///
    /// Get a tarball containing all images and metadata for several image repositories. Shared
    /// layers will be deduplicated.
    ///
    /// See the [Docker API documentation](https://docs.docker.com/reference/api/engine/version/latest/#tag/Image/operation/ImageGetAll)
    /// for more information.
    /// # Arguments
    /// - The `image_names` Vec of image names.
    /// - An optional [Export Images Options](crate::query_parameters::ExportImagesOptions) struct.
    ///   Any `names` set on it are exported along with `image_names`.
    ///
    /// # Returns
    ///  - An uncompressed TAR archive
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::ExportImagesOptionsBuilder;
    ///
    /// let options = ExportImagesOptionsBuilder::default()
    ///     .platform(vec![r#"{"os":"linux","architecture":"amd64"}"#.to_string()])
    ///     .build();
    ///
    /// docker.export_images(&["hello-world", "alpine"], Some(options));
    /// ```
    pub fn export_images(
        &self,
        image_names: &[&str],
        options: Option<impl Into<crate::query_parameters::ExportImagesOptions>>,
    ) -> impl Stream<Item = Result<Bytes, Error>> {
        let options = options.map(Into::into).unwrap_or_default();
        // `names` and `platform` are repeated query parameters, which the options struct can't
        // serialize
        let query: Vec<_> = image_names
            .iter()
            .map(|name| ("names", name.to_string()))
            .chain(
                options
                    .names
                    .into_iter()
                    .flatten()
                    .map(|name| ("names", name)),
            )
            .chain(
                options
                    .platform
                    .into_iter()
                    .flatten()
                    .map(|platform| ("platform", platform)),
            )
            .collect();
        let req = self.build_request(
            "/images/get",
            Builder::new()
                .method(Method::GET)
                .header(CONTENT_TYPE, "application/json"),
            Some(query),
            Ok(BodyType::Left(Full::new(Bytes::new()))),
        );
        self.process_into_body(req)
    }

    /// ---
    ///
    /// # Import Image
    ///
    /// Load a set of images and tags into a repository.
    ///
    /// For details on the format, see the [export image
    /// endpoint](struct.Docker.html#method.export_image).
    ///
    /// # Arguments
    ///  - [Image Import Options](crate::query_parameters::ImportImageOptions) struct.
    ///
    /// # Returns
    ///
    ///  - [Build Info](BuildInfo), wrapped in an asynchronous
    ///    Stream.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::ImportImageOptionsBuilder;
    /// use bollard::errors::Error;
    /// use bollard::body_full;
    ///
    /// use futures_util::stream::{StreamExt, TryStreamExt};
    /// use tokio::fs::File;
    /// use tokio::io::AsyncWriteExt;
    /// use tokio_util::codec;
    ///
    /// let options = ImportImageOptionsBuilder::default()
    ///     .build();
    ///
    /// async move {
    ///     let mut file = File::open("tarball.tar.gz").await.unwrap();
    ///
    ///     let mut byte_stream = codec::FramedRead::new(file, codec::BytesCodec::new()).map(|r| {
    ///         let bytes = r.unwrap().freeze();
    ///         Ok::<_, Error>(bytes)
    ///     });
    ///
    ///     let bytes = byte_stream.next().await.unwrap().unwrap();
    ///
    ///     let mut stream = docker
    ///         .import_image(
    ///             ImportImageOptionsBuilder::default().build(),
    ///             body_full(bytes),
    ///             None,
    ///         );
    ///
    ///     while let Some(response) = stream.next().await {
    ///         // ...
    ///     }
    /// };
    /// ```
    pub fn import_image(
        &self,
        options: impl Into<crate::query_parameters::ImportImageOptions>,
        root_fs: BodyType,
        credentials: Option<HashMap<String, DockerCredentials>>,
    ) -> impl Stream<Item = Result<BuildInfo, Error>> {
        let options = options.into();
        let payload = reject_unsupported_query_list(options.platform.is_some()).map(|()| root_fs);

        let req = self.build_request_with_registry_auth(
            "/images/load",
            Builder::new()
                .method(Method::POST)
                .header(CONTENT_TYPE, "application/x-tar"),
            Some(options),
            payload,
            DockerCredentialsHeader::Config(credentials),
        );

        self.process_into_stream(req).boxed().map(|res| {
            if let Ok(BuildInfo {
                error_detail:
                    Some(ErrorDetail {
                        message: Some(error),
                        ..
                    }),
                ..
            }) = res
            {
                Err(Error::DockerStreamError { error })
            } else {
                res
            }
        })
    }

    /// ---
    ///
    /// # Import Image (stream)
    ///
    /// Load a set of images and tags into a repository, without holding it all in memory at a given point in time
    ///
    /// For details on the format, see the [export image
    /// endpoint](struct.Docker.html#method.export_image).
    ///
    /// # Arguments
    ///  - [Image Import Options](crate::query_parameters::ImportImageOptions) struct.
    ///  - Stream producing `Bytes` of the image
    ///
    /// # Returns
    ///
    ///  - [Build Info](BuildInfo), wrapped in an asynchronous
    ///    Stream.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use bollard::Docker;
    /// # let docker = Docker::connect_with_http_defaults().unwrap();
    /// use bollard::query_parameters::ImportImageOptionsBuilder;
    /// use bollard::errors::Error;
    ///
    /// use futures_util::stream::{StreamExt, TryStreamExt};
    /// use tokio::fs::File;
    /// use tokio::io::AsyncWriteExt;
    /// use tokio_util::codec;
    ///
    /// let options = ImportImageOptionsBuilder::default()
    ///     .build();
    ///
    /// async move {
    ///     let mut file = File::open("tarball.tar.gz").await.unwrap();
    ///
    ///     let mut byte_stream = codec::FramedRead::new(file, codec::BytesCodec::new()).map(|r| {
    ///         r.map(|b| b.freeze())
    ///     });
    ///
    ///     let mut stream = docker
    ///         .import_image_stream(
    ///             ImportImageOptionsBuilder::default().build(),
    ///             byte_stream,
    ///             None,
    ///         );
    ///
    ///     while let Some(response) = stream.next().await {
    ///         // ...
    ///     }
    /// };
    /// ```
    pub fn import_image_stream<S, E>(
        &self,
        options: impl Into<crate::query_parameters::ImportImageOptions>,
        root_fs: S,
        credentials: Option<HashMap<String, DockerCredentials>>,
    ) -> impl Stream<Item = Result<BuildInfo, Error>>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
    {
        // map_err to std::io::Error to use body_try_stream
        let stream = root_fs.map(|res| res.map_err(|e| std::io::Error::other(e)));

        let options = options.into();
        let payload = reject_unsupported_query_list(options.platform.is_some())
            .map(|()| body_try_stream(stream));

        let req = self.build_request_with_registry_auth(
            "/images/load",
            Builder::new()
                .method(Method::POST)
                .header(CONTENT_TYPE, "application/json"),
            Some(options),
            payload,
            DockerCredentialsHeader::Config(credentials),
        );

        self.process_into_stream(req).boxed().map(|res| {
            if let Ok(BuildInfo {
                error_detail:
                    Some(ErrorDetail {
                        message: Some(error),
                        ..
                    }),
                ..
            }) = res
            {
                Err(Error::DockerStreamError { error })
            } else {
                res
            }
        })
    }
}

#[cfg(not(windows))]
#[cfg(test)]
mod tests {

    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use futures_util::TryStreamExt;
    use yup_hyper_mock::HostToReplyConnector;

    use crate::{
        query_parameters::{
            BuildImageOptionsBuilder, CreateImageOptionsBuilder, ExportImageOptionsBuilder,
            ExportImagesOptionsBuilder, PushImageOptionsBuilder,
        },
        Docker, API_DEFAULT_VERSION,
    };

    const PLATFORM: &str = r#"{"os":"linux","architecture":"amd64"}"#;
    const PLATFORM_QUERY: &str =
        "platform=%7B%22os%22%3A%22linux%22%2C%22architecture%22%3A%22amd64%22%7D";

    fn export_mock() -> (Docker, Arc<Mutex<Option<String>>>) {
        let mut connector = HostToReplyConnector::default();
        connector.m.insert(
            String::from("http://127.0.0.1"),
            "HTTP/1.1 200 OK\r\nServer:mock1\r\nContent-Type:application/x-tar\r\nContent-Length:3\r\n\r\ntar".to_string(),
        );
        let query = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&query);
        let docker =
            Docker::connect_with_mock(connector, "127.0.0.1".to_string(), 5, API_DEFAULT_VERSION)
                .unwrap()
                .with_request_modifier(move |req| {
                    *captured.lock().unwrap() = req.uri().query().map(String::from);
                    req
                });
        (docker, query)
    }

    #[tokio::test]
    async fn remove_image_rejects_platform_lists_without_sending_a_request() {
        let (docker, query) = export_mock();

        for platforms in [vec![], vec![PLATFORM.to_string()]] {
            let options = crate::query_parameters::RemoveImageOptions {
                platforms: Some(platforms),
                ..Default::default()
            };
            let error = docker
                .remove_image("hello-world", Some(options), None)
                .await
                .unwrap_err();

            assert!(matches!(
                error,
                crate::errors::Error::URLEncodedError { .. }
            ));
            assert!(query.lock().unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn test_export_image_with_platform() {
        let (docker, query) = export_mock();

        let options = ExportImageOptionsBuilder::default()
            .platform(vec![PLATFORM.to_string()])
            .build();
        docker
            .export_image("hello-world", Some(options))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        assert_eq!(query.lock().unwrap().as_deref(), Some(PLATFORM_QUERY));
    }

    #[tokio::test]
    async fn test_export_images_with_platform() {
        let (docker, query) = export_mock();

        let options = ExportImagesOptionsBuilder::default()
            .names(vec![String::from("busybox")])
            .platform(vec![PLATFORM.to_string()])
            .build();
        docker
            .export_images(&["hello-world", "alpine"], Some(options))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        assert_eq!(
            query.lock().unwrap().as_deref(),
            Some(format!("names=hello-world&names=alpine&names=busybox&{PLATFORM_QUERY}").as_str())
        );
    }

    #[tokio::test]
    async fn test_create_image_with_error() {
        let mut connector = HostToReplyConnector::default();
        connector.m.insert(
            String::from("http://127.0.0.1"),
            "HTTP/1.1 200 OK\r\nServer:mock1\r\nContent-Type:application/json\r\n\r\n{\"status\":\"Pulling from localstack/localstack\",\"id\":\"0.14.2\"}\n{\"errorDetail\":{\"message\":\"Get \\\"[https://registry-1.docker.io/v2/localstack/localstack/manifests/sha256:d7aefdaae6712891f13795f538fd855fe4e5a8722249e9ca965e94b69b83b819](https://registry-1.docker.io/v2/localstack/localstack/manifests/sha256:d7aefdaae6712891f13795f538fd855fe4e5a8722249e9ca965e94b69b83b819/)\\\": EOF\"},\"error\":\"Get \\\"[https://registry-1.docker.io/v2/localstack/localstack/manifests/sha256:d7aefdaae6712891f13795f538fd855fe4e5a8722249e9ca965e94b69b83b819](https://registry-1.docker.io/v2/localstack/localstack/manifests/sha256:d7aefdaae6712891f13795f538fd855fe4e5a8722249e9ca965e94b69b83b819/)\\\": EOF\"}".to_string());

        let docker =
            Docker::connect_with_mock(connector, "127.0.0.1".to_string(), 5, API_DEFAULT_VERSION)
                .unwrap();

        let image = String::from("localstack");

        let result = &docker
            .create_image(
                Some(
                    CreateImageOptionsBuilder::default()
                        .from_image(&image)
                        .build(),
                ),
                None,
                None,
            )
            .try_collect::<Vec<_>>()
            .await;

        assert!(matches!(
            result,
            Err(crate::errors::Error::DockerStreamError { error: _ })
        ));
    }

    #[tokio::test]
    async fn test_push_image_with_error() {
        let mut connector = HostToReplyConnector::default();
        connector.m.insert(
            String::from("http://127.0.0.1"),
            "HTTP/1.1 200 OK\r\nServer:mock1\r\nContent-Type:application/json\r\n\r\n{\"status\":\"The push refers to repository [localhost:5000/centos]\"}\n{\"status\":\"Preparing\",\"progressDetail\":{},\"id\":\"74ddd0ec08fa\"}\n{\"errorDetail\":{\"message\":\"EOF\"},\"error\":\"EOF\"}".to_string());

        let docker =
            Docker::connect_with_mock(connector, "127.0.0.1".to_string(), 5, API_DEFAULT_VERSION)
                .unwrap();

        let image = String::from("centos");

        let result = docker
            .push_image(
                &image[..],
                Some(PushImageOptionsBuilder::default().build()),
                None,
            )
            .try_collect::<Vec<_>>()
            .await;

        assert!(matches!(
            result,
            Err(crate::errors::Error::DockerStreamError { error: _ })
        ));
    }

    #[tokio::test]
    async fn test_build_image_with_error() {
        let mut connector = HostToReplyConnector::default();
        connector.m.insert(
            String::from("http://127.0.0.1"),
            "HTTP/1.1 200 OK\r\nServer:mock1\r\nContent-Type:application/json\r\n\r\n{\"stream\":\"Step 1/2 : FROM alpine\"}\n{\"stream\":\"\\n\"}\n{\"status\":\"Pulling from library/alpine\",\"id\":\"latest\"}\n{\"status\":\"Digest: sha256:bc41182d7ef5ffc53a40b044e725193bc10142a1243f395ee852a8d9730fc2ad\"}\n{\"status\":\"Status: Image is up to date for alpine:latest\"}\n{\"stream\":\" --- 9c6f07244728\\n\"}\n{\"stream\":\"Step 2/2 : RUN cmd.exe /C copy nul bollard.txt\"}\n{\"stream\":\"\\n\"}\n{\"stream\":\" --- Running in d615794caf91\\n\"}\n{\"stream\":\"/bin/sh: cmd.exe: not found\\n\"}\n{\"errorDetail\":{\"code\":127,\"message\":\"The command '/bin/sh -c cmd.exe /C copy nul bollard.txt' returned a non-zero code: 127\"},\"error\":\"The command '/bin/sh -c cmd.exe /C copy nul bollard.txt' returned a non-zero code: 127\"}".to_string());
        let docker =
            Docker::connect_with_mock(connector, "127.0.0.1".to_string(), 5, API_DEFAULT_VERSION)
                .unwrap();

        let dockerfile = String::from(
            r#"FROM alpine
            RUN cmd.exe /C copy nul bollard.txt"#,
        );

        let mut header = tar::Header::new_gnu();
        header.set_path("Dockerfile").unwrap();
        header.set_size(dockerfile.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let mut tar = tar::Builder::new(Vec::new());
        tar.append(&header, dockerfile.as_bytes()).unwrap();

        let uncompressed = tar.into_inner().unwrap();
        let mut c = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        c.write_all(&uncompressed).unwrap();
        let compressed = c.finish().unwrap();

        let result = &docker
            .build_image(
                BuildImageOptionsBuilder::default()
                    .dockerfile("Dockerfile")
                    .t("integration_test_build_image")
                    .pull("true")
                    .rm(true)
                    .build(),
                None,
                Some(http_body_util::Either::Left(compressed.into())),
            )
            .try_collect::<Vec<_>>()
            .await;

        println!("{result:#?}");

        assert!(matches!(
            result,
            Err(crate::errors::Error::DockerStreamError { error: _ })
        ));
    }

    #[cfg(feature = "buildkit_providerless")]
    #[tokio::test]
    async fn session_providers_require_a_buildkit_build() {
        use crate::grpc::build::{ImageBuildSessionProviders, SecretSource};

        // No request is ever issued: an empty mock connector proves the build
        // is refused up front rather than dropping the providers silently.
        let connector = HostToReplyConnector::default();
        let docker =
            Docker::connect_with_mock(connector, "127.0.0.1".to_string(), 5, API_DEFAULT_VERSION)
                .unwrap();

        let providers = ImageBuildSessionProviders::default()
            .set_secret("token", &SecretSource::Env(String::from("MY_TOKEN")));

        let result = docker
            .build_image_with_session_providers(
                // Default builder version is classic, not BuildKit.
                BuildImageOptionsBuilder::default().session("s").build(),
                None,
                None,
                providers,
            )
            .try_collect::<Vec<_>>()
            .await;

        assert!(matches!(
            result,
            Err(crate::errors::Error::MissingVersionBuildkitError {})
        ));
    }
}
