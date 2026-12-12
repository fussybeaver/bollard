//! Builds and pushes an image using a named persistent BuildKit builder.

#[cfg(feature = "buildkit_providerless")]
mod common;

#[cfg(feature = "buildkit_providerless")]
use bollard::{
    grpc::{driver::SolveEvent, registry::ImageRegistryOutput},
    Docker,
};
#[cfg(feature = "buildkit_providerless")]
use futures_util::TryStreamExt;

#[cfg(feature = "buildkit_providerless")]
use bollard_buildkit_proto::moby::buildkit::v1::CacheOptionsEntry;

#[tokio::main]
async fn main() {
    #[cfg(feature = "buildkit_providerless")]
    {
        let docker = Docker::connect_with_socket_defaults().unwrap();

        let registry_addr = if let Ok(addr) = std::env::var("REGISTRY_HTTP_ADDR") {
            addr
        } else {
            panic!("Please set the REGISTRY_HTTP_ADDR environment variable");
        };

        let dockerfile = format!(
            "FROM {registry_addr}/alpine as builder1
    RUN touch bollard.txt
    FROM {registry_addr}/alpine as builder2
    RUN --mount=type=bind,from=builder1,target=mnt cp mnt/bollard.txt buildkit-bollard.txt
    ENTRYPOINT ls buildkit-bollard.txt
    ",
        );

        let compressed = common::gzip_tar([common::TarFile::new(
            "Dockerfile",
            dockerfile.into_bytes(),
            0o755,
        )])
        .unwrap();

        let name = "bollard-buildkit-with-cache-example";

        let mut cache_attrs = std::collections::HashMap::new();
        cache_attrs.insert(String::from("mode"), String::from("max"));
        cache_attrs.insert(
            String::from("ref"),
            format!("{}/buildkit_with_cache:build-cache", registry_addr),
        );
        let cache_from = CacheOptionsEntry {
            r#type: String::from("registry"),
            attrs: std::collections::HashMap::clone(&cache_attrs),
        };
        let cache_to = CacheOptionsEntry {
            r#type: String::from("registry"),
            attrs: cache_attrs,
        };
        let frontend_opts = bollard::grpc::build::ImageBuildFrontendOptions::builder()
            .cachefrom(&cache_from)
            .cacheto(&cache_to)
            .pull(true)
            .build();

        let output = ImageRegistryOutput::builder(&format!("{registry_addr}/{name}:latest"))
            .push(true)
            .consume();

        use bollard::grpc::driver::docker_container::DockerContainerLifecycle;

        let mut buildkit_builder =
            bollard::grpc::driver::docker_container::DockerContainerBuilder::new(&docker);
        buildkit_builder
            .name("bollard-buildkit-with-cache-example")
            .lifecycle(DockerContainerLifecycle::Persistent);
        buildkit_builder.env("JAEGER_TRACE=localhost:6831");
        let driver = buildkit_builder.bootstrap().await.unwrap();

        let load_input =
            bollard::grpc::build::ImageBuildLoadInput::Upload(bytes::Bytes::from(compressed));

        let credentials = bollard::auth::DockerCredentials {
            username: Some("bollard".to_string()),
            password: std::env::var("REGISTRY_PASSWORD").ok(),
            ..Default::default()
        };
        let mut creds_hsh = std::collections::HashMap::new();
        creds_hsh.insert(registry_addr.as_str(), credentials);

        let build_result = driver
            .registry_with_progress(output, frontend_opts, load_input, Some(creds_hsh), None)
            .try_for_each(|event| async move {
                match event {
                    SolveEvent::Progress(batch) => {
                        for vertex in batch.vertexes {
                            println!("{}", vertex.name);
                        }
                        for status in batch.statuses {
                            println!("{}", status.id);
                        }
                    }
                    SolveEvent::Done(response) => {
                        if let Some(digest) =
                            response.exporter_response.get("containerimage.digest")
                        {
                            println!("Pushed image digest {digest}");
                        }
                    }
                    _ => {}
                }
                Ok(())
            })
            .await;

        // Persistent builders retain their daemon and state volume until explicitly stopped or
        // removed. Stop this example's daemon so rerunning it does not leave it active.
        let stop_result = driver.stop().await;
        build_result.and(stop_result).unwrap();
    }
}
