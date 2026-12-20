//! Fixed-capacity OTLP metrics protobuf preflight and construction.

use std::mem::size_of;

use bifrost_oracle::gate::{IngestError, OtlpWireLimits};
use bifrost_oracle::tables::metrics::MetricOutputWidths;
use wyrd_tonic::otlp::metrics::v1::{
    Exemplar, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
    HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, Summary,
    SummaryDataPoint, exemplar, exponential_histogram_data_point, metric, number_data_point,
    summary_data_point,
};
use wyrd_tonic::otlp::metrics_service::ExportMetricsServiceRequest;

use crate::otlp_decode::{
    AnyValueSelection, GROUP_FAN_OUT, MAX_WIRE_GROUP_DEPTH, OtlpDecodePlan, ProjectedOutput,
    RESOURCE_FAN_OUT, WireAccounting, WireFields, WireValue, decode_key_value,
    decode_merged_resource, decode_merged_scope, enforce_expanded_ceiling, fixed_bytes,
    fixed_string, last_bytes_field, malformed, protobuf_i32, protobuf_i64, protobuf_u32,
    repeated_message_count, visit_attribute, visit_merged_resource, visit_merged_scope, wrong_wire,
};

/// Bounded allocation facts for one metrics export.
#[derive(Debug)]
struct MetricsWireFacts {
    /// Immutable limits shared with the transport and Scribe admission path.
    limits: OtlpWireLimits,
    /// Fixed Arrow widths charged per projected point and exemplar.
    widths: MetricOutputWidths,
    /// Exact live public layouts and collection backing bytes.
    decode_bytes: usize,
    /// Conservative projected canonical output.
    output: ProjectedOutput,
}

impl MetricsWireFacts {
    /// Starts a preflight with the root request layout already charged.
    fn new(limits: OtlpWireLimits) -> Self {
        Self {
            limits,
            widths: MetricOutputWidths::new(),
            decode_bytes: size_of::<ExportMetricsServiceRequest>(),
            output: ProjectedOutput::default(),
        }
    }

    /// Charges retained variable-width bytes and generated backing storage.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on arithmetic overflow.
    fn add_value_bytes(&mut self, amount: usize) -> Result<(), IngestError> {
        self.add_decode_bytes(amount)
    }

    /// Charges one data point of generated type `T`, visits its body, and
    /// charges its projected row.
    ///
    /// # Errors
    ///
    /// Returns the refusal from `visit` or a malformed-request error on
    /// arithmetic overflow.
    fn visit_record<T>(
        &mut self,
        body: &[u8],
        visit: fn(&[u8], &mut Self) -> Result<(), IngestError>,
    ) -> Result<(), IngestError> {
        self.output.open(self.decode_bytes, size_of::<T>());
        self.add_decode_bytes(size_of::<T>())?;
        visit(body, self)?;
        self.output.close_record(self.decode_bytes, self.widths.row);
        Ok(())
    }

    /// Charges one exemplar's generated layout and projected fixed width.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on arithmetic overflow.
    fn add_exemplar(&mut self) -> Result<(), IngestError> {
        self.output.add(self.widths.exemplar);
        self.add_decode_bytes(size_of::<Exemplar>())
    }

    /// Charges exact backing for a repeated primitive field.
    ///
    /// # Errors
    ///
    /// Returns a malformed-request error on multiplication or material overflow.
    fn add_primitive<T>(&mut self, count: usize) -> Result<(), IngestError> {
        let bytes = count
            .checked_mul(size_of::<T>())
            .ok_or_else(|| malformed("OTLP metrics primitive capacity overflow"))?;
        self.add_decode_bytes(bytes)
    }
}

impl WireAccounting for MetricsWireFacts {
    fn value_depth(&self) -> usize {
        self.limits.value_depth
    }

    fn decode_bytes_mut(&mut self) -> &mut usize {
        &mut self.decode_bytes
    }
}

/// Preflights a protobuf metrics request without constructing generated messages.
///
/// The returned material fact is the exact live allocation of the request built
/// by [`decode_metrics_protobuf`], including public layouts, collection backing,
/// and retained variable-width values.
///
/// # Errors
///
/// Returns a stable ingest refusal for an oversized request, malformed framing,
/// a known field with the wrong wire type, invalid nesting, arithmetic overflow,
/// or any immutable OTLP cardinality/material limit excess.
pub(crate) fn preflight_metrics_protobuf(
    bytes: &[u8],
    limits: OtlpWireLimits,
) -> Result<OtlpDecodePlan, IngestError> {
    if bytes.len() > limits.request_bytes {
        return Err(IngestError::PayloadTooLarge {
            bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            limit: u64::try_from(limits.request_bytes).unwrap_or(u64::MAX),
        });
    }
    let mut facts = MetricsWireFacts::new(limits);
    let mut fields = WireFields::with_group_depth(bytes, limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(body)) => {
                facts
                    .output
                    .open(facts.decode_bytes, size_of::<ResourceMetrics>());
                facts.add_decode_bytes(size_of::<ResourceMetrics>())?;
                visit_resource_metrics(body, &mut facts)?;
                facts
                    .output
                    .close_group(facts.decode_bytes, RESOURCE_FAN_OUT);
            }
            (1, _) => return Err(wrong_wire("metrics resource group")),
            _ => {}
        }
    }
    enforce_expanded_ceiling(facts.decode_bytes, facts.output.bytes(), limits)?;
    Ok(OtlpDecodePlan {
        wire_bytes: bytes.len(),
        decode_bytes: facts.decode_bytes,
        projected_bytes: facts.output.bytes(),
    })
}

/// Accounts for one resource group and its retained merged resource.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_resource_metrics(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    if let Some(value) = last_bytes_field(bytes, 3)? {
        facts.add_value_bytes(value.len())?;
    }
    visit_merged_resource(bytes, 1, facts)?;
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 3, WireValue::Bytes(_)) => {}
            (2, WireValue::Bytes(body)) => {
                facts
                    .output
                    .open(facts.decode_bytes, size_of::<ScopeMetrics>());
                facts.add_decode_bytes(size_of::<ScopeMetrics>())?;
                visit_scope_metrics(body, facts)?;
                facts.output.close_group(facts.decode_bytes, GROUP_FAN_OUT);
            }
            (1..=3, _) => return Err(wrong_wire("resource metrics")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for one scope group and its metrics.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_scope_metrics(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    if let Some(value) = last_bytes_field(bytes, 3)? {
        facts.add_value_bytes(value.len())?;
    }
    visit_merged_scope(bytes, 1, facts)?;
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 3, WireValue::Bytes(_)) => {}
            (2, WireValue::Bytes(body)) => {
                facts.output.open(facts.decode_bytes, size_of::<Metric>());
                facts.add_decode_bytes(size_of::<Metric>())?;
                visit_metric(body, facts)?;
                facts.output.close_group(facts.decode_bytes, GROUP_FAN_OUT);
            }
            (1..=3, _) => return Err(wrong_wire("scope metrics")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for the final retained data oneof and metric metadata.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_metric(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    for tag in 1..=3 {
        if let Some(value) = last_bytes_field(bytes, tag)? {
            facts.add_value_bytes(value.len())?;
        }
    }
    let selection = select_metric_data_oneof(bytes)?;
    try_for_each_retained_metric_data(bytes, selection, facts.limits.value_depth, |tag, body| {
        visit_metric_data(tag, body, facts)
    })?;
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1..=3, WireValue::Bytes(_)) => {}
            (12, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (tag, WireValue::Bytes(_)) if is_metric_data_tag(tag) => {}
            (tag, _) if matches!(tag, 1..=3 | 12) || is_metric_data_tag(tag) => {
                return Err(wrong_wire("metric"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for one retained occurrence of a metric aggregation message.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_metric_data(
    tag: u32,
    bytes: &[u8],
    facts: &mut MetricsWireFacts,
) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((field_tag, value)) = fields.next()? {
        match (tag, field_tag, value) {
            (5 | 7, 1, WireValue::Bytes(body)) => {
                facts.visit_record::<NumberDataPoint>(body, visit_number_point)?;
            }
            (9, 1, WireValue::Bytes(body)) => {
                facts.visit_record::<HistogramDataPoint>(body, visit_histogram_point)?;
            }
            (10, 1, WireValue::Bytes(body)) => {
                facts
                    .visit_record::<ExponentialHistogramDataPoint>(body, visit_exponential_point)?;
            }
            (11, 1, WireValue::Bytes(body)) => {
                facts.visit_record::<SummaryDataPoint>(body, visit_summary_point)?;
            }
            (7 | 9 | 10, 2, WireValue::Varint(_)) | (7, 3, WireValue::Varint(_)) => {}
            (5 | 11, 1, _) | (7, 1..=3, _) | (9 | 10, 1..=2, _) => {
                return Err(wrong_wire("metric aggregation"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for a scalar number point and its exemplars.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_number_point(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (7, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (5, WireValue::Bytes(exemplar)) => {
                facts.add_exemplar()?;
                visit_exemplar(exemplar, facts)?;
            }
            (2 | 3 | 4 | 6, WireValue::Fixed64(_)) | (8, WireValue::Varint(_)) => {}
            (2..=8, _) => return Err(wrong_wire("number data point")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for an explicit histogram point, including packed numeric arrays.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_histogram_point(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (9, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (8, WireValue::Bytes(exemplar)) => {
                facts.add_exemplar()?;
                visit_exemplar(exemplar, facts)?;
            }
            (6 | 7, WireValue::Fixed64(_)) => facts.add_primitive::<u64>(1)?,
            (6 | 7, WireValue::Bytes(packed)) => {
                let count = packed_fixed64_count(packed)?;
                facts.add_primitive::<u64>(count)?;
            }
            (2..=5 | 11 | 12, WireValue::Fixed64(_)) | (10, WireValue::Varint(_)) => {}
            (2..=12, _) => return Err(wrong_wire("histogram data point")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for an exponential histogram point and both optional bucket ranges.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_exponential_point(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    let positive = repeated_message_count(bytes, 8)?;
    let negative = repeated_message_count(bytes, 9)?;
    if positive != 0 {
        visit_merged_buckets(bytes, 8, facts)?;
    }
    if negative != 0 {
        visit_merged_buckets(bytes, 9, facts)?;
    }
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (11, WireValue::Bytes(exemplar)) => {
                facts.add_exemplar()?;
                visit_exemplar(exemplar, facts)?;
            }
            (8 | 9, WireValue::Bytes(_))
            | (2..=5 | 7 | 12..=14, WireValue::Fixed64(_))
            | (6 | 10, WireValue::Varint(_)) => {}
            (1..=14, _) => return Err(wrong_wire("exponential histogram data point")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for the merged repeated counts in one optional bucket range.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or material overflow.
fn visit_merged_buckets(
    bytes: &[u8],
    wanted_tag: u32,
    facts: &mut MetricsWireFacts,
) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        if tag != wanted_tag {
            continue;
        }
        let WireValue::Bytes(body) = value else {
            return Err(wrong_wire("exponential histogram buckets"));
        };
        let mut bucket_fields = WireFields::with_group_depth(body, facts.limits.value_depth);
        while let Some((bucket_tag, bucket_value)) = bucket_fields.next()? {
            match (bucket_tag, bucket_value) {
                (1, WireValue::Varint(_)) => {}
                (2, WireValue::Varint(_)) => facts.add_primitive::<u64>(1)?,
                (2, WireValue::Bytes(packed)) => {
                    facts.add_primitive::<u64>(packed_varint_count(packed)?)?;
                }
                (1 | 2, _) => return Err(wrong_wire("exponential histogram buckets")),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Accounts for a summary point and every quantile layout.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_summary_point(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (7, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (6, WireValue::Bytes(quantile)) => {
                facts.add_decode_bytes(size_of::<summary_data_point::ValueAtQuantile>())?;
                validate_quantile(quantile, facts.limits.value_depth)?;
            }
            (2..=5, WireValue::Fixed64(_)) | (8, WireValue::Varint(_)) => {}
            (2..=8, _) => return Err(wrong_wire("summary data point")),
            _ => {}
        }
    }
    Ok(())
}

/// Validates one quantile message's two fixed64 fields.
///
/// # Errors
///
/// Returns a malformed-request error for a known field with the wrong wire type.
fn validate_quantile(bytes: &[u8], depth: usize) -> Result<(), IngestError> {
    let mut fields = WireFields::with_group_depth(bytes, depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 2, WireValue::Fixed64(_)) => {}
            (1 | 2, _) => return Err(wrong_wire("summary quantile")),
            _ => {}
        }
    }
    Ok(())
}

/// Accounts for one exemplar, its IDs, and filtered attributes.
///
/// # Errors
///
/// Returns an ingest refusal for invalid framing, wire types, or bounded facts.
fn visit_exemplar(bytes: &[u8], facts: &mut MetricsWireFacts) -> Result<(), IngestError> {
    for tag in [4, 5] {
        if let Some(value) = last_bytes_field(bytes, tag)? {
            facts.add_value_bytes(value.len())?;
        }
    }
    let mut fields = WireFields::with_group_depth(bytes, facts.limits.value_depth);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (7, WireValue::Bytes(attribute)) => visit_attribute(attribute, 0, facts)?,
            (4 | 5, WireValue::Bytes(_)) | (2 | 3 | 6, WireValue::Fixed64(_)) => {}
            (2..=7, _) => return Err(wrong_wire("metric exemplar")),
            _ => {}
        }
    }
    Ok(())
}

/// Constructs a metrics request using only capacities proven by `plan`.
///
/// # Errors
///
/// Returns a malformed-request error if the bytes differ in length from the
/// preflighted input or contain invalid UTF-8, framing, or known wire types.
pub(crate) fn decode_metrics_protobuf(
    bytes: &[u8],
    plan: OtlpDecodePlan,
) -> Result<ExportMetricsServiceRequest, IngestError> {
    if bytes.len() != plan.wire_bytes {
        return Err(malformed("metrics decode input differs from preflight"));
    }
    let count = repeated_message_count(bytes, 1)?;
    let mut resource_metrics = Vec::with_capacity(count);
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(body)) => resource_metrics.push(decode_resource_metrics(body)?),
            (1, _) => return Err(wrong_wire("metrics resource group")),
            _ => {}
        }
    }
    Ok(ExportMetricsServiceRequest { resource_metrics })
}

/// Constructs one resource metrics group with exact repeated capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_resource_metrics(bytes: &[u8]) -> Result<ResourceMetrics, IngestError> {
    let scope_count = repeated_message_count(bytes, 2)?;
    let mut scope_metrics = Vec::with_capacity(scope_count);
    let resource = decode_merged_resource(bytes, 1)?;
    let schema_url = decode_last_string(bytes, 3)?;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 3, WireValue::Bytes(_)) => {}
            (2, WireValue::Bytes(body)) => scope_metrics.push(decode_scope_metrics(body)?),
            (1..=3, _) => return Err(wrong_wire("resource metrics")),
            _ => {}
        }
    }
    Ok(ResourceMetrics {
        resource,
        scope_metrics,
        schema_url,
    })
}

/// Constructs one scope metrics group with exact repeated capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_scope_metrics(bytes: &[u8]) -> Result<ScopeMetrics, IngestError> {
    let metric_count = repeated_message_count(bytes, 2)?;
    let mut metrics = Vec::with_capacity(metric_count);
    let scope = decode_merged_scope(bytes, 1)?;
    let schema_url = decode_last_string(bytes, 3)?;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1 | 3, WireValue::Bytes(_)) => {}
            (2, WireValue::Bytes(body)) => metrics.push(decode_metric(body)?),
            (1..=3, _) => return Err(wrong_wire("scope metrics")),
            _ => {}
        }
    }
    Ok(ScopeMetrics {
        scope,
        metrics,
        schema_url,
    })
}

/// Constructs one metric and merges its final same-variant data run.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, UTF-8, or wire types.
fn decode_metric(bytes: &[u8]) -> Result<Metric, IngestError> {
    let metadata_count = repeated_message_count(bytes, 12)?;
    let selection = select_metric_data_oneof(bytes)?;
    let mut point_count = 0_usize;
    try_for_each_retained_metric_data(bytes, selection, MAX_WIRE_GROUP_DEPTH, |_, body| {
        point_count = point_count
            .checked_add(repeated_message_count(body, 1)?)
            .ok_or_else(|| malformed("metric data-point count overflow"))?;
        Ok(())
    })?;
    let mut metric = Metric {
        name: decode_last_string(bytes, 1)?,
        description: decode_last_string(bytes, 2)?,
        unit: decode_last_string(bytes, 3)?,
        metadata: Vec::with_capacity(metadata_count),
        data: initial_metric_data(selection.tag, point_count),
    };
    try_for_each_retained_metric_data(bytes, selection, MAX_WIRE_GROUP_DEPTH, |_, body| {
        merge_metric_data(
            body,
            metric
                .data
                .as_mut()
                .ok_or_else(|| malformed("selected metric data variant was not initialized"))?,
        )
    })?;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1..=3, WireValue::Bytes(_)) => {}
            (12, WireValue::Bytes(body)) => metric.metadata.push(decode_key_value(body)?),
            (tag, WireValue::Bytes(_)) if is_metric_data_tag(tag) => {}
            (tag, _) if matches!(tag, 1..=3 | 12) || is_metric_data_tag(tag) => {
                return Err(wrong_wire("metric"));
            }
            _ => {}
        }
    }
    Ok(metric)
}

/// Creates the selected aggregation with its exact data-point capacity.
fn initial_metric_data(tag: u32, point_count: usize) -> Option<metric::Data> {
    match tag {
        5 => Some(metric::Data::Gauge(Gauge {
            data_points: Vec::with_capacity(point_count),
        })),
        7 => Some(metric::Data::Sum(Sum {
            data_points: Vec::with_capacity(point_count),
            ..Sum::default()
        })),
        9 => Some(metric::Data::Histogram(Histogram {
            data_points: Vec::with_capacity(point_count),
            ..Histogram::default()
        })),
        10 => Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
            data_points: Vec::with_capacity(point_count),
            ..ExponentialHistogram::default()
        })),
        11 => Some(metric::Data::Summary(Summary {
            data_points: Vec::with_capacity(point_count),
        })),
        _ => None,
    }
}

/// Merges one encoded occurrence into its selected aggregation.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn merge_metric_data(bytes: &[u8], data: &mut metric::Data) -> Result<(), IngestError> {
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (&mut *data, tag, value) {
            (metric::Data::Gauge(gauge), 1, WireValue::Bytes(body)) => {
                gauge.data_points.push(decode_number_point(body)?);
            }
            (metric::Data::Sum(sum), 1, WireValue::Bytes(body)) => {
                sum.data_points.push(decode_number_point(body)?);
            }
            (metric::Data::Sum(sum), 2, WireValue::Varint(value)) => {
                sum.aggregation_temporality = protobuf_i32(value);
            }
            (metric::Data::Sum(sum), 3, WireValue::Varint(value)) => {
                sum.is_monotonic = value != 0;
            }
            (metric::Data::Histogram(histogram), 1, WireValue::Bytes(body)) => {
                histogram.data_points.push(decode_histogram_point(body)?);
            }
            (metric::Data::Histogram(histogram), 2, WireValue::Varint(value)) => {
                histogram.aggregation_temporality = protobuf_i32(value);
            }
            (metric::Data::ExponentialHistogram(histogram), 1, WireValue::Bytes(body)) => {
                histogram.data_points.push(decode_exponential_point(body)?);
            }
            (metric::Data::ExponentialHistogram(histogram), 2, WireValue::Varint(value)) => {
                histogram.aggregation_temporality = protobuf_i32(value);
            }
            (metric::Data::Summary(summary), 1, WireValue::Bytes(body)) => {
                summary.data_points.push(decode_summary_point(body)?);
            }
            (metric::Data::Gauge(_) | metric::Data::Summary(_), 1, _)
            | (metric::Data::Sum(_), 1..=3, _)
            | (metric::Data::Histogram(_) | metric::Data::ExponentialHistogram(_), 1 | 2, _) => {
                return Err(wrong_wire("metric aggregation"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Constructs one scalar point with exact attribute and exemplar capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn decode_number_point(bytes: &[u8]) -> Result<NumberDataPoint, IngestError> {
    let mut point = NumberDataPoint {
        attributes: Vec::with_capacity(repeated_message_count(bytes, 7)?),
        exemplars: Vec::with_capacity(repeated_message_count(bytes, 5)?),
        ..NumberDataPoint::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Fixed64(value)) => point.start_time_unix_nano = value,
            (3, WireValue::Fixed64(value)) => point.time_unix_nano = value,
            (4, WireValue::Fixed64(value)) => {
                point.value = Some(number_data_point::Value::AsDouble(f64::from_bits(value)));
            }
            (5, WireValue::Bytes(body)) => point.exemplars.push(decode_exemplar(body)?),
            (6, WireValue::Fixed64(value)) => {
                point.value = Some(number_data_point::Value::AsInt(protobuf_i64(value)));
            }
            (7, WireValue::Bytes(body)) => point.attributes.push(decode_key_value(body)?),
            (8, WireValue::Varint(value)) => point.flags = protobuf_u32(value),
            (2..=8, _) => return Err(wrong_wire("number data point")),
            _ => {}
        }
    }
    Ok(point)
}

/// Constructs one explicit histogram point with exact primitive capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid packed data, framing, or wire types.
fn decode_histogram_point(bytes: &[u8]) -> Result<HistogramDataPoint, IngestError> {
    let mut point = HistogramDataPoint {
        attributes: Vec::with_capacity(repeated_message_count(bytes, 9)?),
        bucket_counts: Vec::with_capacity(repeated_fixed64_count(bytes, 6)?),
        explicit_bounds: Vec::with_capacity(repeated_fixed64_count(bytes, 7)?),
        exemplars: Vec::with_capacity(repeated_message_count(bytes, 8)?),
        ..HistogramDataPoint::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Fixed64(value)) => point.start_time_unix_nano = value,
            (3, WireValue::Fixed64(value)) => point.time_unix_nano = value,
            (4, WireValue::Fixed64(value)) => point.count = value,
            (5, WireValue::Fixed64(value)) => point.sum = Some(f64::from_bits(value)),
            (6, WireValue::Fixed64(value)) => point.bucket_counts.push(value),
            (6, WireValue::Bytes(packed)) => extend_fixed64(packed, &mut point.bucket_counts)?,
            (7, WireValue::Fixed64(value)) => point.explicit_bounds.push(f64::from_bits(value)),
            (7, WireValue::Bytes(packed)) => extend_doubles(packed, &mut point.explicit_bounds)?,
            (8, WireValue::Bytes(body)) => point.exemplars.push(decode_exemplar(body)?),
            (9, WireValue::Bytes(body)) => point.attributes.push(decode_key_value(body)?),
            (10, WireValue::Varint(value)) => point.flags = protobuf_u32(value),
            (11, WireValue::Fixed64(value)) => point.min = Some(f64::from_bits(value)),
            (12, WireValue::Fixed64(value)) => point.max = Some(f64::from_bits(value)),
            (2..=12, _) => return Err(wrong_wire("histogram data point")),
            _ => {}
        }
    }
    Ok(point)
}

/// Constructs one exponential histogram point with exact bucket capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid packed data, framing, or wire types.
fn decode_exponential_point(bytes: &[u8]) -> Result<ExponentialHistogramDataPoint, IngestError> {
    let mut point = ExponentialHistogramDataPoint {
        attributes: Vec::with_capacity(repeated_message_count(bytes, 1)?),
        positive: decode_merged_buckets(bytes, 8)?,
        negative: decode_merged_buckets(bytes, 9)?,
        exemplars: Vec::with_capacity(repeated_message_count(bytes, 11)?),
        ..ExponentialHistogramDataPoint::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (1, WireValue::Bytes(body)) => point.attributes.push(decode_key_value(body)?),
            (2, WireValue::Fixed64(value)) => point.start_time_unix_nano = value,
            (3, WireValue::Fixed64(value)) => point.time_unix_nano = value,
            (4, WireValue::Fixed64(value)) => point.count = value,
            (5, WireValue::Fixed64(value)) => point.sum = Some(f64::from_bits(value)),
            (6, WireValue::Varint(value)) => point.scale = decode_zigzag_i32(value),
            (7, WireValue::Fixed64(value)) => point.zero_count = value,
            (8 | 9, WireValue::Bytes(_)) => {}
            (10, WireValue::Varint(value)) => point.flags = protobuf_u32(value),
            (11, WireValue::Bytes(body)) => point.exemplars.push(decode_exemplar(body)?),
            (12, WireValue::Fixed64(value)) => point.min = Some(f64::from_bits(value)),
            (13, WireValue::Fixed64(value)) => point.max = Some(f64::from_bits(value)),
            (14, WireValue::Fixed64(value)) => point.zero_threshold = f64::from_bits(value),
            (1..=14, _) => return Err(wrong_wire("exponential histogram data point")),
            _ => {}
        }
    }
    Ok(point)
}

/// Merges every occurrence of one optional bucket message.
///
/// # Errors
///
/// Returns a malformed-request error for invalid packed data, framing, or wire types.
fn decode_merged_buckets(
    bytes: &[u8],
    wanted_tag: u32,
) -> Result<Option<exponential_histogram_data_point::Buckets>, IngestError> {
    let occurrences = repeated_message_count(bytes, wanted_tag)?;
    if occurrences == 0 {
        return Ok(None);
    }
    let count = repeated_varint_count_across_messages(bytes, wanted_tag, 2)?;
    let mut buckets = exponential_histogram_data_point::Buckets {
        bucket_counts: Vec::with_capacity(count),
        ..exponential_histogram_data_point::Buckets::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag != wanted_tag {
            continue;
        }
        let WireValue::Bytes(body) = value else {
            return Err(wrong_wire("exponential histogram buckets"));
        };
        let mut bucket_fields = WireFields::new(body);
        while let Some((bucket_tag, bucket_value)) = bucket_fields.next()? {
            match (bucket_tag, bucket_value) {
                (1, WireValue::Varint(value)) => buckets.offset = decode_zigzag_i32(value),
                (2, WireValue::Varint(value)) => buckets.bucket_counts.push(value),
                (2, WireValue::Bytes(packed)) => {
                    extend_varints(packed, &mut buckets.bucket_counts)?;
                }
                (1 | 2, _) => return Err(wrong_wire("exponential histogram buckets")),
                _ => {}
            }
        }
    }
    Ok(Some(buckets))
}

/// Constructs one summary point with exact quantile and attribute capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn decode_summary_point(bytes: &[u8]) -> Result<SummaryDataPoint, IngestError> {
    let mut point = SummaryDataPoint {
        attributes: Vec::with_capacity(repeated_message_count(bytes, 7)?),
        quantile_values: Vec::with_capacity(repeated_message_count(bytes, 6)?),
        ..SummaryDataPoint::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Fixed64(value)) => point.start_time_unix_nano = value,
            (3, WireValue::Fixed64(value)) => point.time_unix_nano = value,
            (4, WireValue::Fixed64(value)) => point.count = value,
            (5, WireValue::Fixed64(value)) => point.sum = f64::from_bits(value),
            (6, WireValue::Bytes(body)) => point.quantile_values.push(decode_quantile(body)?),
            (7, WireValue::Bytes(body)) => point.attributes.push(decode_key_value(body)?),
            (8, WireValue::Varint(value)) => point.flags = protobuf_u32(value),
            (2..=8, _) => return Err(wrong_wire("summary data point")),
            _ => {}
        }
    }
    Ok(point)
}

/// Constructs one summary quantile value.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn decode_quantile(bytes: &[u8]) -> Result<summary_data_point::ValueAtQuantile, IngestError> {
    let mut value = summary_data_point::ValueAtQuantile::default();
    let mut fields = WireFields::new(bytes);
    while let Some((tag, wire_value)) = fields.next()? {
        match (tag, wire_value) {
            (1, WireValue::Fixed64(bits)) => value.quantile = f64::from_bits(bits),
            (2, WireValue::Fixed64(bits)) => value.value = f64::from_bits(bits),
            (1 | 2, _) => return Err(wrong_wire("summary quantile")),
            _ => {}
        }
    }
    Ok(value)
}

/// Constructs one exemplar with exact filtered-attribute and ID capacities.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire types.
fn decode_exemplar(bytes: &[u8]) -> Result<Exemplar, IngestError> {
    let mut exemplar = Exemplar {
        filtered_attributes: Vec::with_capacity(repeated_message_count(bytes, 7)?),
        span_id: decode_last_bytes(bytes, 4)?,
        trace_id: decode_last_bytes(bytes, 5)?,
        ..Exemplar::default()
    };
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        match (tag, value) {
            (2, WireValue::Fixed64(value)) => exemplar.time_unix_nano = value,
            (3, WireValue::Fixed64(value)) => {
                exemplar.value = Some(exemplar::Value::AsDouble(f64::from_bits(value)));
            }
            (4 | 5, WireValue::Bytes(_)) => {}
            (6, WireValue::Fixed64(value)) => {
                exemplar.value = Some(exemplar::Value::AsInt(protobuf_i64(value)));
            }
            (7, WireValue::Bytes(body)) => {
                exemplar.filtered_attributes.push(decode_key_value(body)?);
            }
            (2..=7, _) => return Err(wrong_wire("metric exemplar")),
            _ => {}
        }
    }
    Ok(exemplar)
}

/// Returns whether `tag` is one of the five OTLP metric aggregation oneof tags
/// (`gauge`, `sum`, `histogram`, `exponential_histogram`, `summary`).
const fn is_metric_data_tag(tag: u32) -> bool {
    matches!(tag, 5 | 7 | 9 | 10 | 11)
}

/// Selects the final same-tag run of a metric aggregation oneof.
///
/// # Errors
///
/// Returns a malformed-request error for a known tag with the wrong wire type
/// or ordinal overflow.
fn select_metric_data_oneof(bytes: &[u8]) -> Result<AnyValueSelection, IngestError> {
    let mut selection = AnyValueSelection::default();
    let mut ordinal = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if !is_metric_data_tag(tag) {
            continue;
        }
        if !matches!(value, WireValue::Bytes(_)) {
            return Err(wrong_wire("message oneof"));
        }
        ordinal = ordinal
            .checked_add(1)
            .ok_or_else(|| malformed("message oneof occurrence overflow"))?;
        if selection.tag != tag {
            selection = AnyValueSelection {
                tag,
                run_start: ordinal,
                nested_count: 0,
            };
        }
    }
    Ok(selection)
}

/// Visits every retained occurrence in the selected metric aggregation oneof run.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, wrong wire types,
/// ordinal overflow, or propagates any error returned by `visitor`.
fn try_for_each_retained_metric_data(
    bytes: &[u8],
    selection: AnyValueSelection,
    group_depth_limit: usize,
    mut visitor: impl FnMut(u32, &[u8]) -> Result<(), IngestError>,
) -> Result<(), IngestError> {
    let mut ordinal = 0_usize;
    let mut fields = WireFields::with_group_depth(bytes, group_depth_limit);
    while let Some((tag, value)) = fields.next()? {
        if !is_metric_data_tag(tag) {
            continue;
        }
        ordinal = ordinal
            .checked_add(1)
            .ok_or_else(|| malformed("metric data occurrence overflow"))?;
        let WireValue::Bytes(body) = value else {
            return Err(wrong_wire("metric data"));
        };
        if ordinal >= selection.run_start && tag == selection.tag {
            visitor(tag, body)?;
        }
    }
    Ok(())
}

/// Decodes the final singular string into exact-capacity backing.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, wire type, or UTF-8.
fn decode_last_string(bytes: &[u8], tag: u32) -> Result<String, IngestError> {
    last_bytes_field(bytes, tag)?
        .map(fixed_string)
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Decodes the final singular bytes field into exact-capacity backing.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing or wire type.
fn decode_last_bytes(bytes: &[u8], tag: u32) -> Result<Vec<u8>, IngestError> {
    Ok(last_bytes_field(bytes, tag)?.map_or_else(Vec::new, fixed_bytes))
}

/// Counts fixed64 values across packed and unpacked occurrences.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, wire type, or packed length.
fn repeated_fixed64_count(bytes: &[u8], wanted_tag: u32) -> Result<usize, IngestError> {
    let mut count = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag != wanted_tag {
            continue;
        }
        let amount = match value {
            WireValue::Fixed64(_) => 1,
            WireValue::Bytes(packed) => packed_fixed64_count(packed)?,
            _ => return Err(wrong_wire("repeated fixed64 field")),
        };
        count = count
            .checked_add(amount)
            .ok_or_else(|| malformed("repeated fixed64 count overflow"))?;
    }
    Ok(count)
}

/// Counts fixed64 elements in one packed payload.
///
/// # Errors
///
/// Returns a malformed-request error when the payload length is not divisible by eight.
fn packed_fixed64_count(bytes: &[u8]) -> Result<usize, IngestError> {
    if !bytes.len().is_multiple_of(8) {
        return Err(malformed("packed fixed64 payload has a partial value"));
    }
    Ok(bytes.len() / 8)
}

/// Counts protobuf varints in one packed payload.
///
/// # Errors
///
/// Returns a malformed-request error for a truncated or over-wide varint.
fn packed_varint_count(bytes: &[u8]) -> Result<usize, IngestError> {
    let mut count = 0_usize;
    let mut fields = WireFields::new(bytes);
    while fields.cursor < bytes.len() {
        fields.read_varint()?;
        count = count
            .checked_add(1)
            .ok_or_else(|| malformed("packed varint count overflow"))?;
    }
    Ok(count)
}

/// Counts repeated varints across merged singular message occurrences.
///
/// # Errors
///
/// Returns a malformed-request error for invalid framing, wire types, or overflow.
fn repeated_varint_count_across_messages(
    bytes: &[u8],
    parent_tag: u32,
    child_tag: u32,
) -> Result<usize, IngestError> {
    let mut count = 0_usize;
    let mut fields = WireFields::new(bytes);
    while let Some((tag, value)) = fields.next()? {
        if tag != parent_tag {
            continue;
        }
        let WireValue::Bytes(body) = value else {
            return Err(wrong_wire("optional repeated-varint message"));
        };
        let mut child_fields = WireFields::new(body);
        while let Some((tag, value)) = child_fields.next()? {
            if tag != child_tag {
                continue;
            }
            let amount = match value {
                WireValue::Varint(_) => 1,
                WireValue::Bytes(packed) => packed_varint_count(packed)?,
                _ => return Err(wrong_wire("repeated varint field")),
            };
            count = count
                .checked_add(amount)
                .ok_or_else(|| malformed("repeated varint count overflow"))?;
        }
    }
    Ok(count)
}

/// Appends packed fixed64 values without changing destination capacity.
///
/// # Errors
///
/// Returns a malformed-request error for a partial trailing value.
fn extend_fixed64(bytes: &[u8], values: &mut Vec<u64>) -> Result<(), IngestError> {
    packed_fixed64_count(bytes)?;
    for chunk in bytes.as_chunks::<8>().0 {
        values.push(u64::from_le_bytes(*chunk));
    }
    Ok(())
}

/// Appends packed doubles without changing destination capacity.
///
/// # Errors
///
/// Returns a malformed-request error for a partial trailing value.
fn extend_doubles(bytes: &[u8], values: &mut Vec<f64>) -> Result<(), IngestError> {
    packed_fixed64_count(bytes)?;
    for chunk in bytes.as_chunks::<8>().0 {
        values.push(f64::from_bits(u64::from_le_bytes(*chunk)));
    }
    Ok(())
}

/// Appends packed varints without changing destination capacity.
///
/// # Errors
///
/// Returns a malformed-request error for a truncated or over-wide varint.
fn extend_varints(bytes: &[u8], values: &mut Vec<u64>) -> Result<(), IngestError> {
    let mut fields = WireFields::new(bytes);
    while fields.cursor < bytes.len() {
        values.push(fields.read_varint()?);
    }
    Ok(())
}

/// Decodes a protobuf zig-zag signed 32-bit value.
fn decode_zigzag_i32(value: u64) -> i32 {
    let low = protobuf_u32(value);
    let magnitude = low >> 1;
    let sign = 0_u32.wrapping_sub(low & 1);
    i32::from_le_bytes((magnitude ^ sign).to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp_decode::MAX_WIRE_GROUP_DEPTH;
    use crate::otlp_decode::tests::{
        assert_fixed_attributes as assert_attributes_exact, assert_fixed_resource,
        assert_fixed_scope, push_raw_message_field as push_bytes_field, push_varint,
    };
    use crate::otlp_metrics_json::metrics_capacity as decoded_capacity;
    use bifrost_oracle::limits::OTLP_WIRE_LIMITS;
    use wyrd_tonic::otlp::common::v1::{
        AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList, any_value,
    };
    use wyrd_tonic::otlp::resource::v1::Resource;
    use wyrd_tonic::prost::Message;

    /// Creates one recursive attribute used across all metric shapes.
    fn attribute(key: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::KvlistValue(KeyValueList {
                    values: vec![KeyValue {
                        key: "nested".to_owned(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::ArrayValue(ArrayValue {
                                values: vec![AnyValue {
                                    value: Some(any_value::Value::BytesValue(vec![1, 2, 3])),
                                }],
                            })),
                        }),
                    }],
                })),
            }),
        }
    }

    /// Creates an exemplar with IDs and filtered attributes.
    fn exemplar_fixture() -> Exemplar {
        Exemplar {
            filtered_attributes: vec![attribute("filtered")],
            time_unix_nano: 44,
            span_id: vec![4; 8],
            trace_id: vec![5; 16],
            value: Some(exemplar::Value::AsDouble(2.5)),
        }
    }

    /// Creates a request covering every generated metric aggregation shape.
    fn metrics_fixture() -> ExportMetricsServiceRequest {
        let number = NumberDataPoint {
            attributes: vec![attribute("number")],
            start_time_unix_nano: 1,
            time_unix_nano: 2,
            exemplars: vec![exemplar_fixture()],
            flags: 1,
            value: Some(number_data_point::Value::AsInt(-7)),
        };
        let histogram = HistogramDataPoint {
            attributes: vec![attribute("histogram")],
            start_time_unix_nano: 3,
            time_unix_nano: 4,
            count: 3,
            sum: Some(6.0),
            bucket_counts: vec![1, 2],
            explicit_bounds: vec![3.5],
            exemplars: vec![exemplar_fixture()],
            flags: 1,
            min: Some(1.0),
            max: Some(4.0),
        };
        let exponential = ExponentialHistogramDataPoint {
            attributes: vec![attribute("exponential")],
            start_time_unix_nano: 5,
            time_unix_nano: 6,
            count: 4,
            sum: Some(9.0),
            scale: -2,
            zero_count: 1,
            positive: Some(exponential_histogram_data_point::Buckets {
                offset: -3,
                bucket_counts: vec![1, 0, 2],
            }),
            negative: Some(exponential_histogram_data_point::Buckets {
                offset: 1,
                bucket_counts: vec![1],
            }),
            flags: 1,
            exemplars: vec![exemplar_fixture()],
            min: Some(-2.0),
            max: Some(8.0),
            zero_threshold: 0.01,
        };
        let summary = SummaryDataPoint {
            attributes: vec![attribute("summary")],
            start_time_unix_nano: 7,
            time_unix_nano: 8,
            count: 2,
            sum: 3.0,
            quantile_values: vec![summary_data_point::ValueAtQuantile {
                quantile: 0.5,
                value: 1.5,
            }],
            flags: 1,
        };
        let metrics = vec![
            Metric {
                name: "gauge".to_owned(),
                description: "current".to_owned(),
                unit: "1".to_owned(),
                metadata: vec![attribute("metadata")],
                data: Some(metric::Data::Gauge(Gauge {
                    data_points: vec![number.clone()],
                })),
            },
            Metric {
                name: "sum".to_owned(),
                data: Some(metric::Data::Sum(Sum {
                    data_points: vec![number],
                    aggregation_temporality: 2,
                    is_monotonic: true,
                })),
                ..Metric::default()
            },
            Metric {
                name: "histogram".to_owned(),
                data: Some(metric::Data::Histogram(Histogram {
                    data_points: vec![histogram],
                    aggregation_temporality: 1,
                })),
                ..Metric::default()
            },
            Metric {
                name: "exponential".to_owned(),
                data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: vec![exponential],
                    aggregation_temporality: 2,
                })),
                ..Metric::default()
            },
            Metric {
                name: "summary".to_owned(),
                data: Some(metric::Data::Summary(Summary {
                    data_points: vec![summary],
                })),
                ..Metric::default()
            },
        ];
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![attribute("resource")],
                    dropped_attributes_count: 2,
                    entity_refs: vec![EntityRef {
                        schema_url: "entity-schema".to_owned(),
                        r#type: "service".to_owned(),
                        id_keys: vec!["service.name".to_owned()],
                        description_keys: vec!["service.version".to_owned()],
                    }],
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "sdk".to_owned(),
                        version: "1.2.3".to_owned(),
                        attributes: vec![attribute("scope")],
                        dropped_attributes_count: 3,
                    }),
                    metrics,
                    schema_url: "scope-schema".to_owned(),
                }],
                schema_url: "resource-schema".to_owned(),
            }],
        }
    }

    /// Asserts that all generated variable-width storage has exact capacity.
    ///
    /// # Panics
    ///
    /// Panics when any decoded collection retains spare capacity.
    fn assert_exact_capacities(request: &ExportMetricsServiceRequest) {
        assert_eq!(
            request.resource_metrics.len(),
            request.resource_metrics.capacity()
        );
        for resource_group in &request.resource_metrics {
            assert_eq!(
                resource_group.schema_url.len(),
                resource_group.schema_url.capacity()
            );
            assert_eq!(
                resource_group.scope_metrics.len(),
                resource_group.scope_metrics.capacity()
            );
            if let Some(resource) = &resource_group.resource {
                assert_fixed_resource(resource);
            }
            for scope_group in &resource_group.scope_metrics {
                assert_eq!(
                    scope_group.schema_url.len(),
                    scope_group.schema_url.capacity()
                );
                assert_eq!(scope_group.metrics.len(), scope_group.metrics.capacity());
                if let Some(scope) = &scope_group.scope {
                    assert_fixed_scope(scope);
                }
                for metric in &scope_group.metrics {
                    assert_eq!(metric.name.len(), metric.name.capacity());
                    assert_eq!(metric.description.len(), metric.description.capacity());
                    assert_eq!(metric.unit.len(), metric.unit.capacity());
                    assert_eq!(metric.metadata.len(), metric.metadata.capacity());
                    assert_attributes_exact(&metric.metadata);
                    assert_metric_data_exact(metric.data.as_ref());
                }
            }
        }
    }

    /// Asserts exact point, primitive, exemplar, and quantile capacities.
    ///
    /// # Panics
    ///
    /// Panics when any aggregation storage retains spare capacity.
    fn assert_metric_data_exact(data: Option<&metric::Data>) {
        match data {
            Some(metric::Data::Gauge(value)) => {
                assert_eq!(value.data_points.len(), value.data_points.capacity());
                value.data_points.iter().for_each(assert_number_exact);
            }
            Some(metric::Data::Sum(value)) => {
                assert_eq!(value.data_points.len(), value.data_points.capacity());
                value.data_points.iter().for_each(assert_number_exact);
            }
            Some(metric::Data::Histogram(value)) => {
                assert_eq!(value.data_points.len(), value.data_points.capacity());
                for point in &value.data_points {
                    assert_point_common(
                        &point.attributes,
                        point.attributes.capacity(),
                        &point.exemplars,
                        point.exemplars.capacity(),
                    );
                    assert_eq!(point.bucket_counts.len(), point.bucket_counts.capacity());
                    assert_eq!(
                        point.explicit_bounds.len(),
                        point.explicit_bounds.capacity()
                    );
                }
            }
            Some(metric::Data::ExponentialHistogram(value)) => {
                assert_eq!(value.data_points.len(), value.data_points.capacity());
                for point in &value.data_points {
                    assert_point_common(
                        &point.attributes,
                        point.attributes.capacity(),
                        &point.exemplars,
                        point.exemplars.capacity(),
                    );
                    for buckets in [point.positive.as_ref(), point.negative.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        assert_eq!(
                            buckets.bucket_counts.len(),
                            buckets.bucket_counts.capacity()
                        );
                    }
                }
            }
            Some(metric::Data::Summary(value)) => {
                assert_eq!(value.data_points.len(), value.data_points.capacity());
                for point in &value.data_points {
                    assert_eq!(point.attributes.len(), point.attributes.capacity());
                    assert_attributes_exact(&point.attributes);
                    assert_eq!(
                        point.quantile_values.len(),
                        point.quantile_values.capacity()
                    );
                }
            }
            None => {}
        }
    }

    /// Asserts exact capacities below one number point.
    ///
    /// # Panics
    ///
    /// Panics when attributes or exemplars retain spare capacity.
    fn assert_number_exact(point: &NumberDataPoint) {
        assert_point_common(
            &point.attributes,
            point.attributes.capacity(),
            &point.exemplars,
            point.exemplars.capacity(),
        );
    }

    /// Asserts exact capacities common to points carrying exemplars.
    ///
    /// # Panics
    ///
    /// Panics when attributes, exemplars, IDs, or filtered attributes have spare capacity.
    fn assert_point_common(
        attributes: &[KeyValue],
        attribute_capacity: usize,
        exemplars: &[Exemplar],
        exemplar_capacity: usize,
    ) {
        assert_eq!(attributes.len(), attribute_capacity);
        assert_attributes_exact(attributes);
        assert_eq!(exemplars.len(), exemplar_capacity);
        for exemplar in exemplars {
            assert_eq!(
                exemplar.filtered_attributes.len(),
                exemplar.filtered_attributes.capacity()
            );
            assert_attributes_exact(&exemplar.filtered_attributes);
            assert_eq!(exemplar.span_id.len(), exemplar.span_id.capacity());
            assert_eq!(exemplar.trace_id.len(), exemplar.trace_id.capacity());
        }
    }

    /// Verifies round-trip parity, exact capacities, and exact admitted bytes.
    #[test]
    fn metrics_fixed_decode_covers_all_generated_shapes() {
        let request = metrics_fixture();
        let bytes = request.encode_to_vec();
        let plan = preflight_metrics_protobuf(&bytes, OTLP_WIRE_LIMITS).expect("preflight");
        let decoded = decode_metrics_protobuf(&bytes, plan).expect("decode");
        assert_eq!(decoded, request);
        assert_exact_capacities(&decoded);
        assert_eq!(plan.decode_bytes, decoded_capacity(&decoded));
    }

    /// Verifies duplicate singular strings allocate only their final retained value.
    #[test]
    fn metrics_fixed_decode_retains_only_final_singular_string() {
        let mut metric = Vec::new();
        push_bytes_field(&mut metric, 1, b"discarded-name");
        push_bytes_field(&mut metric, 1, b"kept");
        let mut scope = Vec::new();
        push_bytes_field(&mut scope, 2, &metric);
        let mut resource = Vec::new();
        push_bytes_field(&mut resource, 2, &scope);
        let mut bytes = Vec::new();
        push_bytes_field(&mut bytes, 1, &resource);

        let plan = preflight_metrics_protobuf(&bytes, OTLP_WIRE_LIMITS).expect("preflight");
        let decoded = decode_metrics_protobuf(&bytes, plan).expect("decode");
        assert_eq!(
            decoded.resource_metrics[0].scope_metrics[0].metrics[0].name,
            "kept"
        );
        assert_exact_capacities(&decoded);
        assert_eq!(plan.decode_bytes, decoded_capacity(&decoded));
    }

    /// Verifies alternating array/list recursion is rejected beyond the configured depth.
    #[test]
    fn metrics_preflight_rejects_value_depth_plus_one() {
        let mut value = AnyValue {
            value: Some(any_value::Value::StringValue("leaf".to_owned())),
        };
        for depth in 0..=OTLP_WIRE_LIMITS.value_depth {
            value = if depth % 2 == 0 {
                AnyValue {
                    value: Some(any_value::Value::ArrayValue(ArrayValue {
                        values: vec![value],
                    })),
                }
            } else {
                AnyValue {
                    value: Some(any_value::Value::KvlistValue(KeyValueList {
                        values: vec![KeyValue {
                            key: "k".to_owned(),
                            value: Some(value),
                        }],
                    })),
                }
            };
        }
        let mut request = metrics_fixture();
        request.resource_metrics[0]
            .resource
            .as_mut()
            .expect("resource")
            .attributes[0]
            .value = Some(value);
        assert!(preflight_metrics_protobuf(&request.encode_to_vec(), OTLP_WIRE_LIMITS).is_err());
    }

    /// Verifies deprecated unknown groups use a fixed bounded stack.
    #[test]
    fn metrics_preflight_rejects_unknown_group_depth_plus_one() {
        let mut bytes = Vec::new();
        for _ in 0..=MAX_WIRE_GROUP_DEPTH {
            push_varint(&mut bytes, (100_u64 << 3) | 3);
        }
        for _ in 0..=MAX_WIRE_GROUP_DEPTH {
            push_varint(&mut bytes, (100_u64 << 3) | 4);
        }
        assert!(preflight_metrics_protobuf(&bytes, OTLP_WIRE_LIMITS).is_err());
    }
}
