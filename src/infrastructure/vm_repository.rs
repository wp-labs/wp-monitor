use super::vm_utils::{
    SliceFoldOp, align_points_to_grid, fold_instant_rows, series_label_key, snapshot_slice_bounds,
    take_folded_rows, ts_to_rfc3339,
};
use crate::domain::layer_metrics::LayerMetrics;
use crate::domain::model::{
    LogTypeNode, MetricsSnapshot, NodeTimeSeries, ParseNode, SinkGroupNode, SinkLeafNode,
    SourceNode, SysMetrics, TimePoint, TimeRangeQuery,
};
use crate::domain::vm_repository::{
    PackageFilter, TimeSeriesMetricMode, VmRepository, VmSnapshotData,
};
use crate::shared::error::{AppError, AppReason};
use async_trait::async_trait;
use chrono::Utc;
use orion_error::{OperationContext, prelude::*};
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use tracing::{debug, warn};

/// 转义 PromQL 正则特殊字符。
fn escape_regex_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// 将 `|` 分隔的多个名称分别转义后重新拼接为正则分支。
fn escape_pipe_separated(s: &str) -> String {
    s.split('|')
        .map(escape_regex_chars)
        .collect::<Vec<_>>()
        .join("|")
}

/// 基于 HTTP 协议访问 VictoriaMetrics 的仓储实现。
pub struct VmHttpRepository {
    client: Client,
    base_url: String,
    wparse_exclude_labels: Vec<String>,
    // 四类范围趋势共用，避免不同页面叠加大范围查询。
    trend_lock: tokio::sync::Mutex<()>,
}

impl VmHttpRepository {
    /// 实时查询统一安全回退秒数，避免读取到尚未稳定写入的尾部点。
    const SAFE_LAG_SECS: i64 = 10;
    /// 节点详情趋势图固定步长策略按 VictoriaMetrics 默认上限 30000 的 2/3 保守取值。
    const DETAIL_MAX_DATA_POINTS: usize = 20_000;
    /// Package 趋势点数硬上限，避免长时间范围生成过密的 query_range 结果。
    const PACKAGE_TREND_MAX_DATA_POINTS: usize = 200;
    const SINK_GROUP_EXCLUDE_MATCHER: &str = r#"sink_group!~"monitor|default|miss|residue|error""#;

    /// 创建仓储实例，自动去掉 base_url 尾部 `/`，避免 URL 拼接重复分隔符。
    pub fn new(base_url: impl Into<String>, wparse_exclude_labels: Vec<String>) -> Self {
        let mut wparse_exclude_labels = wparse_exclude_labels;
        wparse_exclude_labels.sort_unstable();
        wparse_exclude_labels.dedup();
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()
                .expect("reqwest client build"),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            wparse_exclude_labels,
            trend_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 从指标名和已有标签条件构造 wparse 选择器，并排除配置标签的非空值。
    /// `get_layer_metrics` 是显式租户查询，不使用此构造器。
    fn wparse_selector(&self, metric: &str, matchers: Vec<String>) -> String {
        let labels = self.wparse_excluded_matchers(matchers);
        if labels.is_empty() {
            metric.to_string()
        } else {
            format!("{metric}{{{labels}}}")
        }
    }

    /// MetricsQL 的每个 or 分支都需要独立应用排除标签。
    fn wparse_excluded_matchers(&self, mut matchers: Vec<String>) -> String {
        matchers.extend(
            self.wparse_exclude_labels
                .iter()
                .map(|label| format!("{}=\"\"", label)),
        );

        matchers.join(",")
    }

    /// VM 即时查询返回 value 为字符串，这里统一兜底解析为有限 f64。
    fn parse_value(v: &str) -> f64 {
        let x = v.parse::<f64>().unwrap_or(0.0);
        if x.is_finite() {
            (x * 100.0).round() / 100.0
        } else {
            0.0
        }
    }

    /// VM 区间查询的点值可能返回 `NaN` / `Inf` / 非法字符串。
    /// 这些值在时序接口里应保留为空，交给补点逻辑输出 `null`，
    /// 不能吞成 `0.0`，否则会把“无数据”伪装成“零增量”。
    fn parse_optional_value(v: &str) -> Option<f64> {
        let x = v.parse::<f64>().ok()?;
        x.is_finite().then_some((x * 100.0).round() / 100.0)
    }

    /// 将秒级时间戳安全转换为 RFC3339 字符串。
    /// 计算实际查询时间范围，并对右边界做安全回退。
    /// 这里保留用户选择的左边界，避免“本周/今天”等自然时间范围被意外截断。
    fn effective_query_range(query: &TimeRangeQuery) -> Option<(i64, i64)> {
        let requested_start = query.start_time.timestamp();
        let requested_end = query.end_time.timestamp();
        let now_safe_end = Utc::now().timestamp() - Self::SAFE_LAG_SECS;
        let end = requested_end.min(now_safe_end);
        (requested_start < end).then_some((requested_start, end))
    }

    /// 将 VM 点位统一转换为时序点并做非负兜底。
    fn vm_points_to_time_points(values: &[VmPoint]) -> Vec<TimePoint> {
        values
            .iter()
            .map(|p| TimePoint {
                ts: ts_to_rfc3339(p.ts as i64),
                value: p.value.map(|v| v.max(0.0)),
            })
            .collect::<Vec<_>>()
    }

    /// 转义 PromQL 双引号字符串字面量。
    fn escape_promql_string(v: &str) -> String {
        v.replace('\\', r"\\").replace('"', r#"\""#)
    }

    /// 生成 VictoriaMetrics counter 增量表达式。
    /// `increase_pure` 会把窗口内首次出现的 counter 视为从 0 起步，避免漏掉首批样本。
    fn counter_increase_expr(metric_selector: &str, window: &str) -> String {
        format!(r#"increase_pure({metric_selector}[{window}])"#)
    }

    /// 生成“窗口内存在原始样本”的判定表达式。
    /// 仅当窗口内存在至少一个原始点时，才保留对应时序值；
    /// 这样可以把 VictoriaMetrics 因 lookback 语义延展出来的尾部伪 `0`
    /// 重新变回缺失点，最终由补点逻辑输出为 `null`。
    fn counter_presence_expr(metric_selector: &str, window: &str) -> String {
        format!(r#"present_over_time({metric_selector}[{window}])"#)
    }

    /// 为时序表达式增加“窗口内必须存在原始样本”的约束。
    fn guard_timeseries_expr(
        value_expr: String,
        metric_selector: &str,
        window: &str,
        group_labels: &[&str],
    ) -> String {
        let presence_raw = Self::counter_presence_expr(metric_selector, window);
        if group_labels.is_empty() {
            let presence = format!(r#"sum({presence_raw})"#);
            format!(r#"({value_expr}) and ({presence})"#)
        } else {
            let labels = group_labels.join(", ");
            let presence = format!(r#"sum by ({labels}) ({presence_raw})"#);
            format!(r#"({value_expr}) and on ({labels}) ({presence})"#)
        }
    }

    /// 计算速率序列的统计窗口：
    /// - 1s 步长使用 3s，减少单秒抖动；
    /// - 2s 步长使用 4s，保持轻微平滑；
    /// - 5s 及以上默认与 step 一致，避免窗口被过度放大。
    fn rate_window_secs_for_step(step_secs: i64) -> i64 {
        match step_secs {
            0..=1 => 3,
            2 => 4,
            _ => step_secs.max(1),
        }
    }

    /// 按时间范围与目标点数自动计算 query_range 的步长（Grafana 风格）。
    /// 返回值：(step_str, rate_window_str, step_secs)
    ///
    /// step 与 rate_window 必须分开：
    /// - step 决定返回的数据点密度，同时作为 count 模式的统计桶；
    /// - rate 模式的 rate_window 在 1s/2s 步长下使用短窗口平滑采样抖动，较大步长与 step 一致。
    fn auto_step_for_timeseries(
        query: &TimeRangeQuery,
        max_data_points: Option<usize>,
    ) -> (String, String, i64) {
        let total_secs = (query.end_time.timestamp() - query.start_time.timestamp()).max(1);
        let target_points = max_data_points
            .unwrap_or(500)
            .clamp(60, Self::DETAIL_MAX_DATA_POINTS) as i64;
        let raw_step_secs = ((total_secs + target_points - 1) / target_points).max(1);
        let step_secs = Self::nice_step_secs(raw_step_secs);
        Self::step_strings(step_secs)
    }

    fn package_trend_points(max_data_points: Option<usize>) -> usize {
        max_data_points
            .unwrap_or(Self::PACKAGE_TREND_MAX_DATA_POINTS)
            .clamp(60, Self::PACKAGE_TREND_MAX_DATA_POINTS)
    }

    fn step_strings(step_secs: i64) -> (String, String, i64) {
        let rate_window_secs = Self::rate_window_secs_for_step(step_secs);
        (
            format!("{}s", step_secs),
            format!("{}s", rate_window_secs),
            step_secs,
        )
    }

    /// 节点详情趋势图复用自动步长策略，前端通过 ECharts LTTB 按像素宽度降采样。
    fn detail_step_for_timeseries(query: &TimeRangeQuery) -> (String, String, i64, usize) {
        let max_points = 500;
        let (step, rate_window, step_secs) =
            Self::auto_step_for_timeseries(query, Some(max_points));
        (step, rate_window, step_secs, max_points)
    }

    /// 将原始步长归一化到 1/2/5×10^n，符合 Grafana 常见时间分辨率。
    fn nice_step_secs(raw: i64) -> i64 {
        let raw = raw.max(1) as f64;
        let pow10 = 10f64.powf(raw.log10().floor());
        let norm = raw / pow10;
        let factor = if norm <= 1.0 {
            1.0
        } else if norm <= 2.0 {
            2.0
        } else if norm <= 5.0 {
            5.0
        } else {
            10.0
        };
        (factor * pow10).round() as i64
    }

    /// 执行 instant query（单时刻查询）。
    async fn instant_query(
        &self,
        promql: &str,
        at_unix: i64,
    ) -> Result<Vec<VmSeriesValue>, AppError> {
        let url = format!("{}/api/v1/query", self.base_url);
        let ctx = OperationContext::doing("instant_query")
            .with_field("url", url.clone())
            .with_field("promql", promql.to_string());

        let resp = self
            .client
            .get(url)
            .query(&[("query", promql), ("time", &at_unix.to_string())])
            .send()
            .await
            .source_raw_err(
                AppReason::VmRequestFailed,
                "http request to victoria metrics failed",
            )
            .with_context(&ctx)?;

        let resp_body = resp
            .text()
            .await
            .source_raw_err(
                AppReason::VmResponseInvalid,
                "read vm instant query response body failed",
            )
            .with_context(&ctx)?;
        let data: VmQueryResp = serde_json::from_str(&resp_body).source_raw_err(
            AppReason::VmResponseInvalid,
            format!(
                "parse vm instant query response failed, body: {}",
                &resp_body[..resp_body.len().min(500)]
            ),
        )?;
        debug!(
            endpoint = "/api/v1/query",
            result_size = data.data.result.len(),
            "vm_repository.instant_query.success"
        );

        Ok(data
            .data
            .result
            .into_iter()
            .map(|item| VmSeriesValue {
                labels: item.metric,
                ts: item.value[0].as_f64().unwrap_or(0.0),
                value: Self::parse_value(item.value[1].as_str().unwrap_or("0.00")),
            })
            .collect())
    }

    /// 为必填租户构造三个带独立标识标签的 MetricsQL instant query。
    #[cfg(test)]
    fn layer_metrics_query(
        today_window_secs: i64,
        last_minute_window_secs: i64,
        tenant_id: &str,
    ) -> String {
        Self::layer_metrics_query_for_tenant(today_window_secs, last_minute_window_secs, tenant_id)
    }

    /// 按必填租户过滤接收量与 MISS 量，并构造三个首页总量指标查询。
    fn layer_metrics_query_for_tenant(
        today_window_secs: i64,
        last_minute_window_secs: i64,
        tenant_id: &str,
    ) -> String {
        let tenant_id = Self::escape_promql_string(tenant_id);
        let receive_metric = format!(r#"wparse_receive_data{{tenant_id="{}"}}"#, tenant_id);
        let miss_metric = format!(
            r#"wparse_send_to_sink{{sink_group="miss",tenant_id="{}"}}"#,
            tenant_id
        );

        format!(
            r#"label_set(sum(increase({receive_metric}[{today_window_secs}s])), "metric", "today_log_total") or label_set(sum(increase({receive_metric}[{last_minute_window_secs}s])), "metric", "last_minute_increment") or label_set((sum(increase({receive_metric}[{today_window_secs}s])) - (sum(increase({miss_metric}[{today_window_secs}s])) or vector(0))), "metric", "today_analyzed_total")"#
        )
    }

    /// 一次查询获取今日接收量、最近一分钟接收增量和今日解析量。
    async fn query_layer_metrics(
        &self,
        today_range: &TimeRangeQuery,
        last_minute_range: &TimeRangeQuery,
        tenant_id: &str,
    ) -> Result<LayerMetrics, AppError> {
        let today_window_secs =
            (today_range.end_time.timestamp() - today_range.start_time.timestamp()).max(1);
        let last_minute_window_secs = (last_minute_range.end_time.timestamp()
            - last_minute_range.start_time.timestamp())
        .max(1);
        let query = Self::layer_metrics_query_for_tenant(
            today_window_secs,
            last_minute_window_secs,
            tenant_id,
        );
        let rows = self
            .instant_query(&query, today_range.end_time.timestamp())
            .await?;

        let mut metrics = LayerMetrics {
            today_log_total: 0,
            last_minute_increment: 0,
            today_analyzed_total: 0,
        };
        for row in rows {
            let count = if row.value.is_finite() {
                row.value.max(0.0).round() as u64
            } else {
                0
            };
            match row.labels.get("metric").map(String::as_str) {
                Some("today_log_total") => metrics.today_log_total = count,
                Some("last_minute_increment") => metrics.last_minute_increment = count,
                Some("today_analyzed_total") => metrics.today_analyzed_total = count,
                _ => {}
            }
        }
        Ok(metrics)
    }

    /// 执行 range query（时间区间序列查询）。
    async fn range_query(
        &self,
        promql: &str,
        start_unix: i64,
        end_unix: i64,
        step: &str,
    ) -> Result<Vec<VmRangeSeries>, AppError> {
        let url = format!("{}/api/v1/query_range", self.base_url);
        let ctx = OperationContext::doing("range_query")
            .with_field("url", url.clone())
            .with_field("promql", promql.to_string());
        debug!(
            endpoint = "/api/v1/query_range",
            start_unix = start_unix,
            end_unix = end_unix,
            step = step,
            promql = promql,
            "vm_repository.range_query.start"
        );
        let resp = self
            .client
            .get(url)
            .query(&[
                ("query", promql),
                ("start", &start_unix.to_string()),
                ("end", &end_unix.to_string()),
                ("step", step),
            ])
            .send()
            .await
            .source_raw_err(
                AppReason::VmRequestFailed,
                "vm range query http request failed",
            )
            .with_context(&ctx)?;

        let resp_body = resp
            .text()
            .await
            .source_raw_err(
                AppReason::VmResponseInvalid,
                "read vm range query response body failed",
            )
            .with_context(&ctx)?;
        let data: VmRangeResp = serde_json::from_str(&resp_body).source_raw_err(
            AppReason::VmResponseInvalid,
            format!(
                "parse vm range query response failed, body: {}",
                &resp_body[..resp_body.len().min(500)]
            ),
        )?;
        debug!(
            endpoint = "/api/v1/query_range",
            series_size = data.data.result.len(),
            "vm_repository.range_query.success"
        );

        Ok(data
            .data
            .result
            .into_iter()
            .map(|item| VmRangeSeries {
                labels: item.metric,
                values: item
                    .values
                    .into_iter()
                    .map(|vv| VmPoint {
                        ts: vv[0].as_f64().unwrap_or(0.0),
                        value: Self::parse_optional_value(vv[1].as_str().unwrap_or("")),
                    })
                    .collect(),
            })
            .collect())
    }

    /// 构建统一的指标快照结构。
    fn metric(rate: f64, count: u64, collected_at: &str) -> MetricsSnapshot {
        MetricsSnapshot {
            log_rate_eps: rate,
            log_count: count,
            collected_at: collected_at.to_string(),
        }
    }

    /// 用未取整的增量计算速率，仅展示数量时取整。
    fn build_source_nodes(count_rows: Vec<VmSeriesValue>, window_secs: f64) -> Vec<SourceNode> {
        let collected_at = Utc::now().to_rfc3339();
        let mut out = Vec::new();
        for r in count_rows {
            let source_type = r.labels.get("source_type").cloned().unwrap_or_default();
            let source_name = r.labels.get("source_name").cloned().unwrap_or_default();
            out.push(SourceNode {
                id: format!("source:{}:{}", source_type, source_name),
                name: format!("{}:{}", source_type, source_name),
                protocol: source_type,
                metrics: Self::metric(r.value / window_secs, r.value.round() as u64, &collected_at),
            });
        }
        out
    }

    /// 用未取整的增量计算速率，仅展示数量时取整。
    fn build_parse_nodes(count_rows: Vec<VmSeriesValue>, window_secs: f64) -> Vec<ParseNode> {
        let mut pkg_map: HashMap<String, Vec<LogTypeNode>> = HashMap::new();
        let collected_at = Utc::now().to_rfc3339();

        for r in count_rows {
            let pkg = r.labels.get("package_name").cloned().unwrap_or_default();
            let rule = r.labels.get("rule_name").cloned().unwrap_or_default();
            let log = LogTypeNode {
                id: format!("log:{}:{}", pkg, rule),
                name: rule,
                metrics: Self::metric(r.value / window_secs, r.value.round() as u64, &collected_at),
            };
            pkg_map.entry(pkg).or_default().push(log);
        }

        let mut out = Vec::new();
        for (pkg, logs) in pkg_map {
            let total_rate = logs.iter().map(|x| x.metrics.log_rate_eps).sum::<f64>();
            let total_count = logs.iter().map(|x| x.metrics.log_count).sum::<u64>();
            out.push(ParseNode {
                id: format!("package:{}", pkg),
                package_name: pkg,
                metrics: Self::metric(total_rate, total_count, &collected_at),
                logs,
            });
        }
        out
    }

    /// 单次遍历节点统计，组总量在舍入前累加。无名称的数据只计入组。
    fn build_sink_groups(rows: Vec<VmSeriesValue>, window_secs: f64) -> Vec<SinkGroupNode> {
        let mut groups: HashMap<String, (f64, Vec<SinkLeafNode>)> = HashMap::new();
        let collected_at = Utc::now().to_rfc3339();
        let metrics = |value: f64| {
            Self::metric(
                value / window_secs.max(1.0),
                value.round() as u64,
                &collected_at,
            )
        };
        for mut row in rows {
            let group = row.labels.remove("sink_group").unwrap_or_default();
            let (total, sinks) = groups.entry(group.clone()).or_default();
            *total += row.value;
            if let Some(name) = row.labels.remove("sink_name").filter(|s| !s.is_empty()) {
                sinks.push(SinkLeafNode {
                    id: format!("sink:{group}:{name}"),
                    sink_group: group,
                    sink_name: name,
                    metrics: metrics(row.value),
                });
            }
        }
        groups
            .into_iter()
            .map(|(group, (total, sinks))| SinkGroupNode {
                id: format!("group:{group}"),
                sink_group: group,
                metrics: metrics(total),
                sinks,
            })
            .collect()
    }

    /// 节点 ID 解析规则：
    /// - source:source_type:source_name
    /// - log:package_name:rule_name
    /// - group:sink_group
    /// - sink:sink_group:sink_name
    fn parse_node_id(node_id: &str) -> (&str, Vec<&str>) {
        let parts = node_id.split(':').collect::<Vec<_>>();
        if parts.is_empty() {
            return ("unknown", vec![]);
        }
        (parts[0], parts[1..].to_vec())
    }

    /// 计数使用步长，速率使用平滑窗口，断采判断跟随同一窗口。
    /// 根据指标选择器、聚合标签、步长和展示模式构造趋势查询。
    ///
    /// `selector` 是包含指标名及过滤条件的 MetricsQL 选择器。
    /// `labels` 是结果需要保留并用于聚合的标签名。
    /// `step_secs` 是图表相邻采样点的间隔秒数。
    /// `mode` 决定使用计数增量还是速率。
    fn build_trend_query(
        selector: &str,
        labels: &[&str],
        step_secs: i64,
        mode: TimeSeriesMetricMode,
    ) -> String {
        let seconds = match mode {
            TimeSeriesMetricMode::Count => step_secs,
            TimeSeriesMetricMode::Rate => Self::rate_window_secs_for_step(step_secs),
        };
        let window = format!("{seconds}s");
        let sum = format!(
            "sum by ({}) ({})",
            labels.join(", "),
            Self::counter_increase_expr(selector, &window)
        );
        let expr = match mode {
            TimeSeriesMetricMode::Count => sum,
            TimeSeriesMetricMode::Rate => format!("({sum})/{seconds}"),
        };
        Self::guard_timeseries_expr(expr, selector, &window, labels)
    }

    /// 按天数向上取整切片，尽量均分采样点；末尾只剩一个点时并入上一片。
    fn trend_slice_bounds(start: i64, end: i64, step_secs: i64) -> Vec<(i64, i64)> {
        let duration = end - start;
        let slices = (duration + 86_399) / 86_400;
        let point_count = duration / step_secs + 1;
        let span = ((point_count + slices - 1) / slices).max(2) * step_secs;
        let mut bounds = Vec::with_capacity(slices.max(1) as usize);
        let mut left = start;
        while left <= end {
            let next = left + span;
            let last = next + step_secs > end;
            bounds.push((left, if last { end } else { next - step_secs }));
            if last {
                break;
            }
            left = next;
        }
        bounds
    }

    /// 构造快照计数表达式：`sum by (labels) (increase_pure(selector[window]))`。
    fn sum_increase_by(labels: &str, selector: &str, window: &str) -> String {
        format!(
            r#"sum by ({labels}) ({})"#,
            Self::counter_increase_expr(selector, window)
        )
    }

    /// 按天切片查询并累加；`label_names` 与 `sum by` 维度一致。
    async fn query_snapshot_counts<F>(
        &self,
        slices: &[(i64, i64)],
        label_names: &[&str],
        build_query: F,
    ) -> Result<Vec<VmSeriesValue>, AppError>
    where
        F: Fn(&str) -> String,
    {
        let mut acc = HashMap::<Vec<(String, String)>, f64>::new();
        for &(left, right) in slices {
            let window = format!("{}s", (right - left).max(1));
            let batch = self.instant_query(&build_query(&window), right).await?;
            fold_instant_rows(
                &mut acc,
                batch.into_iter().map(|row| (row.labels, row.value)),
                label_names,
                SliceFoldOp::Sum,
            );
        }
        Ok(take_folded_rows(acc, SliceFoldOp::Sum)
            .into_iter()
            .map(|(labels, value)| VmSeriesValue {
                labels,
                ts: 0.0,
                value,
            })
            .collect())
    }

    /// 按业务标签合并跨时间片的同一条序列；忽略返回中的其它标签。
    fn merge_range_series(
        series: &mut Vec<VmRangeSeries>,
        index: &mut HashMap<Vec<(String, String)>, usize>,
        batch: Vec<VmRangeSeries>,
        label_names: &[&str],
    ) {
        for mut row in batch {
            let key = series_label_key(&row.labels, label_names);
            row.labels = key.iter().cloned().collect();
            if let Some(&i) = index.get(&key) {
                series[i].values.append(&mut row.values);
            } else {
                index.insert(key, series.len());
                series.push(row);
            }
        }
    }

    /// 单节点查询已是无标签 `sum(...)`，正常只会有一条序列；取首条转成前端点。
    fn first_series_to_points(series: &[VmRangeSeries]) -> Vec<TimePoint> {
        series
            .first()
            .map(|s| Self::vm_points_to_time_points(&s.values))
            .unwrap_or_default()
    }

    /// 执行范围趋势查询，按统一时间网格合并结果并构造节点曲线。
    ///
    /// `selectors` 是一个或多个 MetricsQL 指标选择器。多个选择器会分别构造趋势表达式并查询。
    /// `labels` 是每条结果序列用于分组的标签，也用于识别和合并跨时间片的同一条序列。
    async fn fetch_scope_timeseries_internal<F>(
        &self,
        query: &TimeRangeQuery,
        max_data_points: Option<usize>,
        selectors: Vec<String>,
        labels: &[&str],
        metric_mode: TimeSeriesMetricMode,
        node_id_builder: F,
    ) -> Result<Vec<NodeTimeSeries>, AppError>
    where
        F: Fn(&HashMap<String, String>) -> String,
    {
        let (step, _, step_secs) = Self::auto_step_for_timeseries(query, max_data_points);
        let rate_window_secs = Self::rate_window_secs_for_step(step_secs);
        let Some((start, end)) = Self::effective_query_range(query) else {
            return Ok(Vec::new());
        };

        debug!(
            start_time = %query.start_time,
            end_time = %query.end_time,
            effective_end_unix = end,
            safe_lag_secs = Self::SAFE_LAG_SECS,
            step = %step,
            max_data_points = max_data_points.unwrap_or(0),
            "vm_repository.scope_timeseries.start"
        );

        // 按原始网格切片，VM 会为每片首点自动读取表达式所需的回看窗口。
        let slices = Self::trend_slice_bounds(start, end, step_secs);
        let mut series = Vec::<VmRangeSeries>::new();
        let mut index = HashMap::<Vec<(String, String)>, usize>::new();
        let _permit = self.trend_lock.lock().await;
        for selector in selectors {
            let query_prom = Self::build_trend_query(&selector, labels, step_secs, metric_mode);
            for &(left, right) in &slices {
                let batch = self.range_query(&query_prom, left, right, &step).await?;
                Self::merge_range_series(&mut series, &mut index, batch, labels);
            }
        }
        drop(_permit);
        // 数量曲线暂不区分“无事件”和“采样缺失”，网格空点按 0 展示，避免曲线断裂。
        let fill_value = matches!(&metric_mode, TimeSeriesMetricMode::Count).then_some(0.0);
        let mut out = Vec::with_capacity(series.len());
        for s in series {
            let node_id = node_id_builder(&s.labels);
            let points = align_points_to_grid(
                start,
                end,
                step_secs,
                Self::vm_points_to_time_points(&s.values),
                fill_value,
            );
            let (log_rate_eps, log_count) = match metric_mode {
                TimeSeriesMetricMode::Rate => (points, Vec::new()),
                TimeSeriesMetricMode::Count => (Vec::new(), points),
            };
            out.push(NodeTimeSeries {
                node_id,
                log_rate_eps,
                log_count,
                step_secs,
                rate_window_secs,
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl VmRepository for VmHttpRepository {
    /// 三个维度按天切片累加后串行执行，降低长窗口 instant 查询峰值。
    async fn fetch_snapshot_data(
        &self,
        query: &TimeRangeQuery,
        filters: Option<Vec<PackageFilter>>,
    ) -> Result<VmSnapshotData, AppError> {
        let Some((at_start, at_end)) = Self::effective_query_range(query) else {
            debug!(
                start_time = %query.start_time,
                end_time = %query.end_time,
                safe_lag_secs = Self::SAFE_LAG_SECS,
                "vm_repository.snapshot.empty_due_to_realtime_boundary"
            );
            return Ok(VmSnapshotData {
                sources: Vec::new(),
                parses: Vec::new(),
                sinks: Vec::new(),
                sys_metrics: SysMetrics {
                    cpu_usage_pct: 0.0,
                    memory_used_mb: 0,
                },
            });
        };
        let window_secs = (at_end - at_start).max(1) as f64;
        let slices = snapshot_slice_bounds(at_start, at_end);
        debug!(
            start_time = %query.start_time,
            end_time = %query.end_time,
            effective_end_unix = at_end,
            window_secs = window_secs,
            slice_count = slices.len(),
            safe_lag_secs = Self::SAFE_LAG_SECS,
            "vm_repository.snapshot.start"
        );

        let source_selector = self.wparse_selector("wparse_receive_data", Vec::new());
        let parse_selectors: Vec<String> = {
            let filters = filters.unwrap_or_default();
            if filters.is_empty() {
                vec![self.wparse_selector("wparse_parse_all", Vec::new())]
            } else {
                filters
                    .iter()
                    .map(|f| {
                        let rule_regex = if f.rule_names.is_empty() {
                            ".*".to_string()
                        } else {
                            f.rule_names
                                .iter()
                                .map(|r| escape_regex_chars(r))
                                .collect::<Vec<_>>()
                                .join("|")
                        };
                        self.wparse_selector(
                            "wparse_parse_all",
                            vec![
                                format!(r#"package_name="{}""#, f.package_name),
                                format!(r#"rule_name=~"^{}$""#, rule_regex),
                            ],
                        )
                    })
                    .collect()
            }
        };
        let sink_selector = self.wparse_selector(
            "wparse_send_to_sink",
            vec![Self::SINK_GROUP_EXCLUDE_MATCHER.to_string()],
        );

        // 首个失败立即返回，避免继续给上游增加负担。
        let source_count = self
            .query_snapshot_counts(&slices, &["source_type", "source_name"], |window| {
                Self::sum_increase_by("source_type, source_name", &source_selector, window)
            })
            .await?;
        let parse_count = self
            .query_snapshot_counts(&slices, &["package_name", "rule_name"], |window| {
                parse_selectors
                    .iter()
                    .map(|selector| {
                        Self::sum_increase_by("package_name, rule_name", selector, window)
                    })
                    .collect::<Vec<_>>()
                    .join(" or ")
            })
            .await?;
        let sink_count = self
            .query_snapshot_counts(&slices, &["sink_group", "sink_name"], |window| {
                Self::sum_increase_by("sink_group, sink_name", &sink_selector, window)
            })
            .await?;

        debug!(
            source_count_rows = source_count.len(),
            parse_count_rows = parse_count.len(),
            sink_count_rows = sink_count.len(),
            "vm_repository.snapshot.series_stats"
        );

        Ok(VmSnapshotData {
            sources: Self::build_source_nodes(source_count, window_secs),
            parses: Self::build_parse_nodes(parse_count, window_secs),
            sinks: Self::build_sink_groups(sink_count, window_secs),
            sys_metrics: SysMetrics {
                cpu_usage_pct: 0.0,
                memory_used_mb: 0,
            },
        })
    }

    /// 查询单节点时间序列：
    /// 1. 根据 node_id 解析节点类型和标签；
    /// 2. 直接使用 rate() 进行区间查询，返回每秒速率；
    /// 3. 统一做非负兜底，避免极端边界出现负值噪声。
    async fn fetch_node_timeseries(
        &self,
        node_id: &str,
        query: &TimeRangeQuery,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<NodeTimeSeries, AppError> {
        let (step, rate_window, step_secs, resolved_max_points) =
            if let Some(points) = max_data_points {
                let (step, rate_window, step_secs) =
                    Self::auto_step_for_timeseries(query, Some(points));
                (step, rate_window, step_secs, points)
            } else {
                Self::detail_step_for_timeseries(query)
            };
        let rate_window_secs = rate_window
            .trim_end_matches('s')
            .parse::<i64>()
            .unwrap_or(0);

        let Some((start, end)) = Self::effective_query_range(query) else {
            debug!(
                node_id = node_id,
                start_time = %query.start_time,
                end_time = %query.end_time,
                safe_lag_secs = Self::SAFE_LAG_SECS,
                "vm_repository.node_timeseries.empty_due_to_realtime_boundary"
            );
            return Ok(NodeTimeSeries {
                node_id: node_id.to_string(),
                log_rate_eps: Vec::new(),
                log_count: Vec::new(),
                step_secs,
                rate_window_secs,
            });
        };
        debug!(
            node_id = node_id,
            start_time = %query.start_time,
            end_time = %query.end_time,
            effective_end_unix = end,
            safe_lag_secs = Self::SAFE_LAG_SECS,
            step = %step,
            max_data_points = resolved_max_points,
            "vm_repository.node_timeseries.start"
        );
        let (kind, parts) = Self::parse_node_id(node_id);

        let range_secs = (end - start).max(1);
        let use_bucket_aggregation = range_secs >= 48 * 3600;
        // 未识别节点类型时返回 0 序列，保证接口语义稳定且不报错。
        // 同时查询两条序列：
        // 1) 平均线：按动态窗口 rate；
        // 2) 数量线：按 step 粒度统计当前桶内的增量数量。
        let selector = match kind {
            "source" if parts.len() >= 2 => {
                let source_type = parts[0];
                let source_name = parts[1];
                let source_type = Self::escape_promql_string(source_type);
                let source_name = Self::escape_promql_string(source_name);
                Some(self.wparse_selector(
                    "wparse_receive_data",
                    vec![
                        format!(r#"source_type="{}""#, source_type),
                        format!(r#"source_name="{}""#, source_name),
                    ],
                ))
            }
            "log" if parts.len() >= 2 => {
                let package = parts[0];
                let rule = parts[1];
                let package = Self::escape_promql_string(package);
                let rule = Self::escape_promql_string(rule);
                Some(self.wparse_selector(
                    "wparse_parse_all",
                    vec![
                        format!(r#"package_name="{}""#, package),
                        format!(r#"rule_name="{}""#, rule),
                    ],
                ))
            }
            "group" if !parts.is_empty() => {
                let g = parts[0];
                let g = Self::escape_promql_string(g);
                Some(self.wparse_selector(
                    "wparse_send_to_sink",
                    vec![
                        format!(r#"sink_group="{}""#, g),
                        Self::SINK_GROUP_EXCLUDE_MATCHER.to_string(),
                    ],
                ))
            }
            "sink" if parts.len() >= 2 => {
                let g = parts[0];
                let s = parts[1];
                let g = Self::escape_promql_string(g);
                let s = Self::escape_promql_string(s);
                Some(self.wparse_selector(
                    "wparse_send_to_sink",
                    vec![
                        format!(r#"sink_group="{}""#, g),
                        format!(r#"sink_name="{}""#, s),
                        Self::SINK_GROUP_EXCLUDE_MATCHER.to_string(),
                    ],
                ))
            }
            _ => None,
        };
        if selector.is_none() {
            warn!(
                node_id = node_id,
                "vm_repository.node_timeseries.unknown_node"
            );
        }
        let avg_rate_base_q = selector.as_ref().map_or_else(
            || "vector(0)".to_string(),
            |selector| {
                Self::guard_timeseries_expr(
                    format!(
                        r#"sum({})/{}"#,
                        Self::counter_increase_expr(selector, &rate_window),
                        rate_window_secs
                    ),
                    selector,
                    &rate_window,
                    &[],
                )
            },
        );
        let count_q = selector.as_ref().map_or_else(
            || "vector(0)".to_string(),
            |selector| {
                Self::guard_timeseries_expr(
                    format!(r#"sum({})"#, Self::counter_increase_expr(selector, &step)),
                    selector,
                    &step,
                    &[],
                )
            },
        );
        let rate_q = if use_bucket_aggregation {
            format!(
                "avg_over_time(({})[{}:{}s])",
                avg_rate_base_q,
                step.as_str(),
                30
            )
        } else {
            avg_rate_base_q.clone()
        };
        let query_prom = match metric_mode {
            TimeSeriesMetricMode::Rate => rate_q,
            TimeSeriesMetricMode::Count => count_q,
        };
        let series = self.range_query(&query_prom, start, end, &step).await?;
        // 数量曲线暂不区分“无事件”和“采样缺失”，网格空点按 0 展示，避免曲线断裂。
        let fill_value = matches!(&metric_mode, TimeSeriesMetricMode::Count).then_some(0.0);
        let points = align_points_to_grid(
            start,
            end,
            step_secs,
            Self::first_series_to_points(&series),
            fill_value,
        );

        debug!(
            node_id = node_id,
            metric_mode = ?metric_mode,
            points = points.len(),
            "vm_repository.node_timeseries.success"
        );

        let (log_rate_eps, log_count) = match metric_mode {
            TimeSeriesMetricMode::Rate => (points, Vec::new()),
            TimeSeriesMetricMode::Count => (Vec::new(), points),
        };

        Ok(NodeTimeSeries {
            node_id: node_id.to_string(),
            log_rate_eps,
            log_count,
            step_secs,
            rate_window_secs,
        })
    }

    /**
     * 获取多个节点的时序数据。
     */
    async fn fetch_parse_timeseries(
        &self,
        query: &TimeRangeQuery,
        package_name: &str,
        rule_names: &str,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let package_selector = if package_name == ".*" {
            ".*".to_string()
        } else {
            format!("^{}$", escape_pipe_separated(package_name))
        };
        let rule_selector = if rule_names == ".*" {
            ".*".to_string()
        } else {
            format!("^{}$", escape_pipe_separated(rule_names))
        };
        let base_selector = self.wparse_selector(
            "wparse_parse_all",
            vec![
                format!(r#"package_name=~"{}""#, package_selector),
                format!(r#"rule_name=~"{}""#, rule_selector),
            ],
        );
        self.fetch_scope_timeseries_internal(
            query,
            max_data_points,
            vec![base_selector],
            &["package_name", "rule_name"],
            metric_mode,
            |labels| {
                let package_name = labels
                    .get("package_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let rule_name = labels
                    .get("rule_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                format!("{}:{}", package_name, rule_name)
            },
        )
        .await
    }

    /// 在选择器内合并包趋势条件。保留包与规则的配对，避免同名规则跨包匹配。
    async fn fetch_packages_timeseries(
        &self,
        query: &TimeRangeQuery,
        filters: &[(String, String)],
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        if filters.is_empty() {
            return Ok(Vec::new());
        }
        let max_data_points = Some(Self::package_trend_points(max_data_points));
        // 以已验证的 18 包为每批上限。同一包的所有规则始终在同一批内求并集。
        const PACKAGES_PER_BATCH: usize = 18;
        let mut by_package = std::collections::BTreeMap::<&str, Vec<String>>::new();
        for (pkg, rules) in filters {
            let branch = self.wparse_excluded_matchers(vec![
                format!(r#"package_name=~"^{}$""#, escape_regex_chars(pkg)),
                format!(r#"rule_name=~"^{}$""#, escape_pipe_separated(rules)),
            ]);
            by_package.entry(pkg).or_default().push(branch);
        }
        let packages = by_package
            .into_values()
            .map(|parts| parts.join(" or "))
            .collect::<Vec<_>>();
        let selectors = packages
            .chunks(PACKAGES_PER_BATCH)
            .map(|batch| format!("wparse_parse_all{{{}}}", batch.join(" or ")))
            .collect();
        self.fetch_scope_timeseries_internal(
            query,
            max_data_points,
            selectors,
            &["package_name"],
            metric_mode,
            |labels| {
                labels
                    .get("package_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string())
            },
        )
        .await
    }

    async fn fetch_source_timeseries(
        &self,
        query: &TimeRangeQuery,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let selector = self.wparse_selector("wparse_receive_data", Vec::new());
        self.fetch_scope_timeseries_internal(
            query,
            max_data_points,
            vec![selector],
            &["source_type", "source_name"],
            metric_mode,
            |labels| {
                let source_type = labels
                    .get("source_type")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let source_name = labels
                    .get("source_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                format!("source:{}:{}", source_type, source_name)
            },
        )
        .await
    }

    async fn fetch_sink_timeseries(
        &self,
        query: &TimeRangeQuery,
        sink_group: Option<&str>,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let mut sink_matchers = vec![Self::SINK_GROUP_EXCLUDE_MATCHER.to_string()];
        if let Some(group) = sink_group {
            sink_matchers.push(format!(r#"sink_group=~"^{}$""#, escape_regex_chars(group)));
        }
        let selector = self.wparse_selector("wparse_send_to_sink", sink_matchers);
        self.fetch_scope_timeseries_internal(
            query,
            max_data_points,
            vec![selector],
            &["sink_group", "sink_name"],
            metric_mode,
            |labels| {
                let group = labels
                    .get("sink_group")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let sink = labels
                    .get("sink_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                format!("sink:{}:{}", group, sink)
            },
        )
        .await
    }

    async fn get_layer_metrics(
        &self,
        today_range: &TimeRangeQuery,
        last_minute_range: &TimeRangeQuery,
        tenant_id: &str,
    ) -> Result<LayerMetrics, AppError> {
        self.query_layer_metrics(today_range, last_minute_range, tenant_id)
            .await
    }
}

/// -------- VictoriaMetrics 响应结构定义（仅用于反序列化） --------
#[derive(Debug, Deserialize)]
struct VmQueryResp {
    data: VmQueryData,
}

#[derive(Debug, Deserialize)]
struct VmQueryData {
    result: Vec<VmQueryItem>,
}

#[derive(Debug, Deserialize)]
struct VmQueryItem {
    metric: HashMap<String, String>,
    value: [serde_json::Value; 2],
}

#[derive(Debug, Clone)]
struct VmSeriesValue {
    /// 时序标签（VM API 的 metric 字段），不是指标名。
    labels: HashMap<String, String>,
    #[allow(dead_code)]
    ts: f64,
    value: f64,
}

#[derive(Debug, Deserialize)]
struct VmRangeResp {
    data: VmRangeData,
}

#[derive(Debug, Deserialize)]
struct VmRangeData {
    result: Vec<VmRangeItem>,
}

#[derive(Debug, Deserialize)]
struct VmRangeItem {
    metric: HashMap<String, String>,
    values: Vec<[serde_json::Value; 2]>,
}

#[derive(Debug, Clone)]
struct VmRangeSeries {
    #[allow(dead_code)]
    /// 时序标签（VM API 的 metric 字段），不是指标名。
    labels: HashMap<String, String>,
    values: Vec<VmPoint>,
}

#[derive(Debug, Clone)]
struct VmPoint {
    ts: f64,
    value: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::{VmHttpRepository, VmPoint, VmRangeSeries, VmSeriesValue};
    use std::collections::HashMap;

    #[test]
    fn parse_optional_value_keeps_invalid_range_values_as_none() {
        assert_eq!(
            VmHttpRepository::parse_optional_value("12.345"),
            Some(12.35)
        );
        assert_eq!(VmHttpRepository::parse_optional_value("NaN"), None);
        assert_eq!(VmHttpRepository::parse_optional_value("+Inf"), None);
        assert_eq!(VmHttpRepository::parse_optional_value("bad-value"), None);
    }

    #[test]
    fn vm_points_to_time_points_preserves_nulls_for_invalid_values() {
        let points = VmHttpRepository::vm_points_to_time_points(&[
            VmPoint {
                ts: 1782872640.0,
                value: Some(400.0),
            },
            VmPoint {
                ts: 1782872800.0,
                value: None,
            },
        ]);

        assert_eq!(points.len(), 2);
        assert_eq!(points[0].value, Some(400.0));
        assert_eq!(points[1].value, None);
    }

    #[test]
    fn first_series_to_points_preserves_nulls_for_invalid_values() {
        let series = vec![VmRangeSeries {
            labels: HashMap::new(),
            values: vec![
                VmPoint {
                    ts: 1782872640.0,
                    value: Some(400.0),
                },
                VmPoint {
                    ts: 1782872800.0,
                    value: None,
                },
            ],
        }];

        let points = VmHttpRepository::first_series_to_points(&series);
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].value, Some(400.0));
        assert_eq!(points[1].value, None);
    }

    /// 验证低步长速率查询使用平滑窗口，同时保持原有图表步长。
    #[test]
    fn rate_window_secs_for_step_smooths_short_intervals() {
        assert_eq!(VmHttpRepository::rate_window_secs_for_step(0), 3);
        assert_eq!(VmHttpRepository::rate_window_secs_for_step(1), 3);
        assert_eq!(VmHttpRepository::rate_window_secs_for_step(2), 4);
        assert_eq!(VmHttpRepository::rate_window_secs_for_step(5), 5);
        assert_eq!(VmHttpRepository::rate_window_secs_for_step(60), 60);
    }

    #[test]
    fn layer_metrics_query_combines_counts_with_distinct_labels() {
        assert_eq!(
            VmHttpRepository::layer_metrics_query(86_400, 60, "tenant-1"),
            r#"label_set(sum(increase(wparse_receive_data{tenant_id="tenant-1"}[86400s])), "metric", "today_log_total") or label_set(sum(increase(wparse_receive_data{tenant_id="tenant-1"}[60s])), "metric", "last_minute_increment") or label_set((sum(increase(wparse_receive_data{tenant_id="tenant-1"}[86400s])) - (sum(increase(wparse_send_to_sink{sink_group="miss",tenant_id="tenant-1"}[86400s])) or vector(0))), "metric", "today_analyzed_total")"#
        );
    }

    #[test]
    fn snapshot_rates_use_unrounded_counts() {
        let row = |name: &str, value| VmSeriesValue {
            labels: HashMap::from([
                ("package_name".into(), "pkg".into()),
                ("rule_name".into(), name.into()),
            ]),
            ts: 0.0,
            value,
        };
        let sources = VmHttpRepository::build_source_nodes(vec![row("a", 12.6)], 10.0);
        assert_eq!(sources[0].metrics.log_count, 13);
        assert!((sources[0].metrics.log_rate_eps - 1.26).abs() < 1e-12);
        let packages =
            VmHttpRepository::build_parse_nodes(vec![row("a", 12.4), row("b", 8.4)], 10.0);
        let pkg = &packages[0];
        assert_eq!(pkg.metrics.log_count, 20);
        assert!((pkg.metrics.log_rate_eps - 2.08).abs() < 1e-12);
        assert_eq!(pkg.logs[0].metrics.log_count, 12);
        assert!((pkg.logs[0].metrics.log_rate_eps - 1.24).abs() < 1e-12);
    }

    #[test]
    fn trend_count_and_rate_use_matching_presence_windows() {
        use super::TimeSeriesMetricMode::{Count, Rate};
        for (step, mode, window, divisor) in [
            (1, Count, 1, ""),
            (1, Rate, 3, "/3"),
            (2, Rate, 4, "/4"),
            (2000, Rate, 2000, "/2000"),
        ] {
            let q = VmHttpRepository::build_trend_query("m", &["a", "b"], step, mode);
            assert!(q.contains(&format!("increase_pure(m[{window}s])")));
            assert!(q.contains(&format!("present_over_time(m[{window}s])")));
            assert!(q.contains("and on (a, b)"));
            assert_eq!(q.matches('/').count(), usize::from(!divisor.is_empty()));
            assert!(q.contains(divisor));
        }
    }

    #[test]
    fn sink_totals_include_unnamed_rows_before_rounding() {
        let row = |group: &str, name: Option<&str>, value| {
            let mut labels = HashMap::from([("sink_group".into(), group.to_owned())]);
            if let Some(name) = name {
                labels.insert("sink_name".into(), name.to_owned());
            }
            VmSeriesValue {
                labels,
                value,
                ts: 0.0,
            }
        };
        let groups = VmHttpRepository::build_sink_groups(
            vec![
                row("a", Some("one"), 120.4),
                row("a", Some("two"), 79.4),
                row("a", None, 5.0),
                row("b", Some("one"), 8.0),
                row("c", Some(""), 1.0),
            ],
            10.0,
        );
        let group = |name: &str| groups.iter().find(|g| g.sink_group == name).unwrap();
        assert_eq!(group("a").metrics.log_count, 205);
        assert!((group("a").metrics.log_rate_eps - 20.48).abs() < 1e-10);
        assert_eq!(group("a").sinks.len(), 2);
        assert_eq!(group("b").metrics.log_count, 8);
        assert!(group("c").sinks.is_empty());
        assert_eq!(group("c").metrics.log_count, 1);
    }

    #[test]
    fn package_trend_point_limit_has_a_fixed_ceiling() {
        assert_eq!(VmHttpRepository::package_trend_points(None), 200);
        assert_eq!(VmHttpRepository::package_trend_points(Some(500)), 200);
        assert_eq!(VmHttpRepository::package_trend_points(Some(20_000)), 200);
        assert_eq!(VmHttpRepository::package_trend_points(Some(100)), 100);
        assert_eq!(VmHttpRepository::package_trend_points(Some(10)), 60);
    }

    #[test]
    fn trend_slice_bounds_split_week_and_keep_short_ranges() {
        let week = VmHttpRepository::trend_slice_bounds(0, 7 * 86_400, 2_000);
        assert_eq!(week.len(), 7);
        assert_eq!(week[0], (0, 86_000));
        assert_eq!(week[6], (528_000, 604_800));
        assert_eq!(
            VmHttpRepository::trend_slice_bounds(0, 3_600, 60),
            vec![(0, 3_600)]
        );
    }

    type CallLog = actix_web::web::Data<std::sync::Mutex<Vec<HashMap<String, String>>>>;

    /// 启动本地 VM mock，返回仓储、调用日志和关闭句柄。
    async fn mock_vm(
        path: &str,
        handler: impl Fn(HashMap<String, String>, usize) -> actix_web::HttpResponse
        + Clone
        + Send
        + Sync
        + 'static,
    ) -> (VmHttpRepository, actix_web::dev::ServerHandle, CallLog) {
        use actix_web::{App, HttpServer, web};
        let calls = CallLog::new(std::sync::Mutex::new(Vec::new()));
        let records = calls.clone();
        let path = path.to_string();
        let server = HttpServer::new(move || {
            let handler = handler.clone();
            let path = path.clone();
            App::new().app_data(records.clone()).route(
                &path,
                web::get().to(
                    move |params: web::Query<HashMap<String, String>>, calls: CallLog| {
                        let handler = handler.clone();
                        async move {
                            let mut log = calls.lock().unwrap();
                            log.push(params.into_inner());
                            let n = log.len();
                            let last = log.last().unwrap().clone();
                            drop(log);
                            handler(last, n)
                        }
                    },
                ),
            )
        })
        .workers(1)
        .bind(("127.0.0.1", 0))
        .unwrap();
        let repo = VmHttpRepository::new(
            format!("http://{}", server.addrs()[0]),
            vec!["tenant_id".into()],
        );
        let server = server.run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        (repo, handle, calls)
    }

    fn assert_day_slices(calls: &[HashMap<String, String>], start: i64, end: i64, step: i64) {
        let mut next = start;
        for call in calls {
            assert_eq!(call["start"], next.to_string());
            assert_eq!(call["step"], format!("{step}s"));
            assert_eq!(call["query"], calls[0]["query"]);
            next = call["end"].parse::<i64>().unwrap() + step;
        }
        assert_eq!(next, end + step);
    }

    /// 7 天趋势按天切片；断采保留空值；任一片失败整轮失败。
    #[actix_web::test]
    async fn week_trends_slice_by_day_and_fail_closed() {
        use super::{TimeRangeQuery, TimeSeriesMetricMode, VmRepository};
        use actix_web::HttpResponse;
        let (repo, handle, calls) = mock_vm("/api/v1/query_range", |p, n| {
            if p["query"].contains("fail_here") {
                return HttpResponse::ServiceUnavailable().finish();
            }
            let start = p["start"].parse::<i64>().unwrap();
            let end = p["end"].parse::<i64>().unwrap();
            let step = p["step"].trim_end_matches('s').parse::<usize>().unwrap();
            let values = (start..=end)
                .step_by(step)
                .map(|t| serde_json::json!([t, t.to_string()]))
                .collect::<Vec<_>>();
            // 第二片返回空，核对速率断采补空。
            let rows = if n == 2 {
                vec![]
            } else {
                vec![serde_json::json!({
                    "metric": {"source_name":"x","source_type":"tcp"},
                    "values": values
                })]
            };
            HttpResponse::Ok().json(serde_json::json!({"data":{"result":rows}}))
        })
        .await;
        let week = TimeRangeQuery::new("2026-12-01T00:00:00Z", "2026-12-08T00:00:00Z").unwrap();
        let src = repo
            .fetch_source_timeseries(&week, None, TimeSeriesMetricMode::Rate)
            .await
            .unwrap();
        let failed = repo
            .fetch_sink_timeseries(&week, Some("fail_here"), None, TimeSeriesMetricMode::Rate)
            .await;
        handle.stop(false).await;
        assert!(failed.is_err());
        assert_eq!(src[0].node_id, "source:tcp:x");
        assert_eq!(src[0].log_rate_eps.len(), 304);
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 8); // 7 片成功 + 1 片失败即停
        assert_day_slices(
            &log[..7],
            week.start_time.timestamp(),
            week.end_time.timestamp(),
            2000,
        );
        assert!(log[0]["query"].contains("present_over_time"));
        assert!(log[7]["query"].contains(VmHttpRepository::SINK_GROUP_EXCLUDE_MATCHER));
        for (i, point) in src[0].log_rate_eps.iter().enumerate() {
            let t = week.start_time.timestamp() + i as i64 * 2000;
            let expected = if (44..88).contains(&i) || i == 303 {
                None
            } else {
                Some(t as f64)
            };
            assert_eq!(point.value, expected);
        }
    }

    /// 选择器内合并包条件；超过 18 包分批；点数封顶；失败不返回残缺曲线。
    #[actix_web::test]
    async fn package_trends_merge_in_selector_and_batch() {
        use super::{TimeRangeQuery, TimeSeriesMetricMode, VmRepository};
        use actix_web::HttpResponse;
        let (repo, handle, calls) = mock_vm("/api/v1/query_range", |p, _| {
            if p["query"].contains("fail_here") {
                return HttpResponse::ServiceUnavailable().finish();
            }
            let start = p["start"].parse::<i64>().unwrap();
            let mut rows = Vec::new();
            for i in 0..19 {
                let name = format!("p{i:02}");
                if p["query"].contains(&format!(r#"package_name=~"^{name}$""#)) {
                    rows.push(serde_json::json!({
                        "metric": {"package_name": name},
                        "values": [[start, "3"]]
                    }));
                }
            }
            HttpResponse::Ok().json(serde_json::json!({"data":{"result":rows}}))
        })
        .await;
        let week = TimeRangeQuery::new("2026-12-01T00:00:00Z", "2026-12-08T00:00:00Z").unwrap();
        let filters_18 = (0..18)
            .map(|i| (format!("p{i:02}"), format!("r{i:02}")))
            .collect::<Vec<_>>();
        let rate = repo
            .fetch_packages_timeseries(&week, &filters_18, Some(20_000), TimeSeriesMetricMode::Rate)
            .await
            .unwrap();
        // 超过 18 包会先跑完第一批，再在第二批首片失败，整轮不返回残缺结果。
        let mut filters_19 = filters_18;
        filters_19.push(("p18".into(), "fail_here".into()));
        let failed = repo
            .fetch_packages_timeseries(&week, &filters_19, None, TimeSeriesMetricMode::Rate)
            .await;
        handle.stop(false).await;
        assert!(failed.is_err());
        assert_eq!(rate.len(), 18);
        assert_eq!(rate[0].step_secs, 5_000);
        assert!(rate[0].log_rate_eps.len() <= 200);
        assert_eq!(rate[0].log_rate_eps[0].value, Some(3.0));
        assert_eq!(rate[0].log_rate_eps[1].value, None);
        let log = calls.lock().unwrap();
        // 成功一轮 7 片 + 失败轮：第一批 7 片后第二批首片失败。
        assert_eq!(log.len(), 15);
        assert_day_slices(
            &log[..7],
            week.start_time.timestamp(),
            week.end_time.timestamp(),
            5_000,
        );
        assert_day_slices(
            &log[7..14],
            week.start_time.timestamp(),
            week.end_time.timestamp(),
            5_000,
        );
        let q = &log[0]["query"];
        assert_eq!(q.matches("increase_pure(").count(), 1);
        assert_eq!(q.matches("present_over_time(").count(), 1);
        assert!(q.contains(r#"tenant_id="" or package_name="#));
        assert!(q.contains(r#"package_name=~"^p00$",rule_name=~"^r00$""#));
        assert!(!log[14]["query"].contains("p00"));
        assert!(log[14]["query"].contains("fail_here"));
    }

    /// 快照按天切片：7 天共 7 片 × 3 维，片内窗口 ≤1 天，跨片增量求和。
    #[actix_web::test]
    async fn snapshot_queries_three_dimensions_serially() {
        use super::{TimeRangeQuery, VmRepository};
        use actix_web::HttpResponse;
        let (repo, handle, calls) = mock_vm("/api/v1/query", |p, _| {
            let rows = if p["query"].contains("wparse_parse_all") {
                serde_json::json!([
                    {"metric":{"package_name":"pkg","rule_name":"a"},"value":[0,"12"]},
                    {"metric":{"package_name":"pkg","rule_name":"b"},"value":[0,"8"]}
                ])
            } else {
                serde_json::json!([])
            };
            HttpResponse::Ok().json(serde_json::json!({"data":{"result":rows}}))
        })
        .await;
        let range = TimeRangeQuery::new("2026-12-01T00:00:00Z", "2026-12-08T00:00:00Z").unwrap();
        let snapshot = repo.fetch_snapshot_data(&range, None).await.unwrap();
        handle.stop(false).await;
        assert_eq!(snapshot.parses[0].logs.len(), 2);
        // 7 片各返回 12+8，求和后总量为 140。
        assert_eq!(snapshot.parses[0].metrics.log_count, 140);
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 21);
        let start = range.start_time.timestamp();
        let end = range.end_time.timestamp();
        let expected_times: Vec<String> = (1..=7)
            .map(|day| (start + day * 86_400).min(end).to_string())
            .collect();
        for (dim, metric) in [
            "wparse_receive_data",
            "wparse_parse_all",
            "wparse_send_to_sink",
        ]
        .into_iter()
        .enumerate()
        {
            let dim_calls = &log[dim * 7..(dim + 1) * 7];
            for (i, call) in dim_calls.iter().enumerate() {
                assert_eq!(call["time"], expected_times[i]);
                assert!(call["query"].contains(metric));
                assert!(
                    call["query"].contains("[86400s]"),
                    "slice window must be one day, got {}",
                    call["query"]
                );
                assert!(!call["query"].contains("[604800s]"));
                assert!(!call["query"].contains(" or "));
            }
        }
        assert!(log[14]["query"].contains(VmHttpRepository::SINK_GROUP_EXCLUDE_MATCHER));
    }

    /// 短窗口快照仍一次查询，窗口等于整段时长。
    #[actix_web::test]
    async fn snapshot_queries_short_range_once_per_dimension() {
        use super::{TimeRangeQuery, VmRepository};
        use actix_web::HttpResponse;
        let (repo, handle, calls) = mock_vm("/api/v1/query", |_p, _| {
            HttpResponse::Ok().json(serde_json::json!({"data":{"result":[]}}))
        })
        .await;
        let range = TimeRangeQuery::new("2026-12-08T00:00:00Z", "2026-12-08T01:00:00Z").unwrap();
        let _ = repo.fetch_snapshot_data(&range, None).await.unwrap();
        handle.stop(false).await;
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 3);
        for call in log.iter() {
            assert_eq!(call["time"], range.end_time.timestamp().to_string());
            assert!(call["query"].contains("[3600s]"));
        }
    }
}
