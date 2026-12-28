#[cfg(feature = "otel")]
pub fn init_otel(
    service_name: &str,
) -> anyhow::Result<opentelemetry_sdk::metrics::SdkMeterProvider> {
    use opentelemetry::KeyValue;
    use opentelemetry_sdk::Resource;
    let resource = Resource::new(vec![KeyValue::new("service.name", service_name.to_string())]);
    let exporter = opentelemetry_otlp::MetricExporter::builder().with_tonic().build()?;
    let reader = opentelemetry_sdk::metrics::PeriodicReader::builder(
        exporter,
        opentelemetry_sdk::runtime::Tokio,
    )
    .build();
    let provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_resource(resource)
        .with_reader(reader)
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());
    Ok(provider)
}

#[cfg(not(feature = "otel"))]
pub fn init_otel(_service_name: &str) -> anyhow::Result<()> {
    Ok(())
}
