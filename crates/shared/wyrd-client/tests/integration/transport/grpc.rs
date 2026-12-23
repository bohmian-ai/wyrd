use wyrd_client::transport::config::GrpcConfig;

#[test]
fn grpc_rejects_unknown_fields() {
    let r: Result<GrpcConfig, _> = serde_json::from_str(
        r#"{"endpoint":"http://localhost:50051","timeout_ms":5000,"connect_retries":1,"unknown_field":true}"#,
    );
    assert!(r.is_err());
}
