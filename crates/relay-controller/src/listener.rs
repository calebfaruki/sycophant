use tonic::service::{Interceptor, InterceptorLayer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerClass {
    PersonToken,
    ChannelToken,
}

#[allow(clippy::result_large_err)]
pub fn class_layer(class: ListenerClass) -> InterceptorLayer<impl Interceptor + Clone> {
    InterceptorLayer::new(move |mut req: tonic::Request<()>| {
        req.extensions_mut().insert(class);
        Ok::<_, tonic::Status>(req)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::Request;
    use tonic::body::Body;
    use tower::util::ServiceExt;
    use tower::{Layer, Service};

    #[tokio::test]
    async fn the_layer_stamps_the_class_on_the_extensions() {
        use http_body_util::{BodyExt, Full};

        let inner = tower::service_fn(|req: Request<Body>| async move {
            let class: ListenerClass = *req
                .extensions()
                .get()
                .expect("the layer must stamp the class");
            let resp = http::Response::builder()
                .status(200)
                .body(Full::new(bytes::Bytes::from(format!("{class:?}"))))
                .unwrap();
            Ok::<_, std::convert::Infallible>(resp)
        });
        let mut svc = class_layer(ListenerClass::ChannelToken).layer(inner);
        let resp = svc
            .ready()
            .await
            .unwrap()
            .call(Request::new(Body::empty()))
            .await
            .unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"ChannelToken");
    }
}
