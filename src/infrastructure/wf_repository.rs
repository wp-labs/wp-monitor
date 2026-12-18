use super::vm_utils::{
    SliceFoldOp, align_points_to_grid, fold_instant_rows, snapshot_slice_bounds, take_folded_rows,
    ts_to_rfc3339,
};
use crate::domain::model::{NodeTimeSeries, TimePoint, TimeRangeQuery};
use crate::domain::wf_repository::{
    WfAlertMetrics, WfPipelineReceiver, WfPipelineResponse, WfPipelineRule, WfPipelineWindow,
    WfRepository, WfRuleItem, WfRuleMachineItem, WfSourceItem, WfSourceMachineItem,
    WfStateMachineItem, WfTimeseriesQuery, WfWindowItem, WfWindowMetric,
};
use crate::shared::error::{AppError, AppReason};
use async_trait::async_trait;
use chrono::Utc;
use orion_error::{OperationContext, conversion::ToStructError, prelude::*};
use reqwest::Client;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use tracing::debug;

/// VictoriaMetrics HTTP 仓储，负责 wfusion 引擎指标的 PromQL 查询。
pub struct WfVmRepository {
    client: Client,
    base_url: String,
    // 同一个实例的所有 Actix 工作线程共享配额，限制概览和时序子查询叠加。
    query_slots: tokio::sync::Semaphore,
}

// ── VM API 响应类型 ──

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

struct VmSeriesValue {
    /// 时序标签（VM API 的 metric 字段），不是指标名。
    labels: HashMap<String, String>,
    value: f64,
    ts: f64, // Unix timestamp of the sample, used for dedup
}
struct VmRangeSeries {
    /// 时序标签（VM API 的 metric 字段），不是指标名。
    labels: HashMap<String, String>,
    values: Vec<(i64, f64)>,
}

// ── 实现 ──

impl WfVmRepository {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()
                .expect("reqwest client build"),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            query_slots: tokio::sync::Semaphore::new(4),
        }
    }

    fn parse_value(v: &str) -> f64 {
        let v = v.parse::<f64>().unwrap_or(0.0);
        if v.is_finite() { v } else { 0.0 }
    }

    /// 与 wparse 一致：右边界回退，避开尚未稳定写入的尾部点。
    const SAFE_LAG_SECS: i64 = 10;

    fn effective_query_range(query: &TimeRangeQuery) -> Option<(i64, i64)> {
        let start = query.start_time.timestamp();
        let requested_end = query.end_time.timestamp();
        let end = requested_end.min(Utc::now().timestamp() - Self::SAFE_LAG_SECS);
        (start < end).then_some((start, end))
    }

    /// 子查询失败时 log warn 并降级为空列表，保证部分数据正常展示。
    async fn guard(
        res: impl std::future::Future<Output = Result<Vec<VmSeriesValue>, AppError>>,
    ) -> Vec<VmSeriesValue> {
        res.await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "wf sub-query failed, using default");
            Vec::new()
        })
    }

    fn auto_step(query: &TimeRangeQuery, max_data_points: Option<usize>) -> (String, String, i64) {
        let total_secs = (query.end_time.timestamp() - query.start_time.timestamp()).max(1);
        let target = max_data_points.unwrap_or(480).clamp(60, 2000) as i64;
        let raw = ((total_secs + target - 1) / target).max(1);
        let step = Self::nice_step(raw);
        let rate_window = step.max(1);
        (format!("{}s", step), format!("{}s", rate_window), step)
    }

    fn nice_step(raw: i64) -> i64 {
        let raw = (raw.max(1)) as f64;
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

    fn count_series(series: &[VmSeriesValue]) -> u32 {
        series.len() as u32
    }

    fn pick_metric_value(series: &[VmSeriesValue]) -> f64 {
        series.first().map(|s| s.value).unwrap_or(0.0)
    }

    /// 按 window_name 分组，每组取时间戳最新的那条的 value。
    fn pick_latest_by_window_name(series: &[VmSeriesValue]) -> BTreeMap<&str, f64> {
        let mut map: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
        for s in series {
            let name = match s.labels.get("window_name") {
                Some(n) => n.as_str(),
                None => continue,
            };
            let entry = map.entry(name).or_default();
            if s.ts > entry.0 {
                *entry = (s.ts, s.value);
            }
        }
        map.into_iter().map(|(k, (_, v))| (k, v)).collect()
    }

    fn range_to_time_points(values: &[(i64, f64)]) -> Vec<TimePoint> {
        values
            .iter()
            .map(|(ts, val)| TimePoint {
                ts: ts_to_rfc3339(*ts),
                value: if val.is_finite() {
                    Some(val.max(0.0))
                } else {
                    None
                },
            })
            .collect()
    }

    /// 按天切片查询并对同标签结果求和；`label_names` 与 `sum by` 维度一致，空表示全局标量。
    async fn query_sliced_sum<F>(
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
                value,
                ts: 0.0,
            })
            .collect())
    }

    /// 按天切片查询并对同标签结果取最大；`label_names` 与聚合维度一致。
    async fn query_sliced_max<F>(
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
                SliceFoldOp::Max,
            );
        }
        Ok(take_folded_rows(acc, SliceFoldOp::Max)
            .into_iter()
            .map(|(labels, value)| VmSeriesValue {
                labels,
                value,
                ts: 0.0,
            })
            .collect())
    }

    /// 按天切片查询并拼接结果（`last_over_time`，随后由调用方按时间戳去重）。
    async fn query_sliced_collect<F>(
        &self,
        slices: &[(i64, i64)],
        build_query: F,
    ) -> Result<Vec<VmSeriesValue>, AppError>
    where
        F: Fn(&str) -> String,
    {
        let mut out = Vec::new();
        for &(left, right) in slices {
            let window = format!("{}s", (right - left).max(1));
            out.extend(self.instant_query(&build_query(&window), right).await?);
        }
        Ok(out)
    }

    // ── VM API ──

    async fn instant_query(
        &self,
        promql: &str,
        at_unix: i64,
    ) -> Result<Vec<VmSeriesValue>, AppError> {
        let _slot = self
            .query_slots
            .acquire()
            .await
            .expect("查询配额由仓储持有");
        let url = format!("{}/api/v1/query", self.base_url);
        let ctx = OperationContext::doing("wf_instant_query")
            .with_field("url", url.clone())
            .with_field("promql", promql.to_string());
        let resp = self
            .client
            .get(&url)
            .query(&[("query", promql), ("time", &at_unix.to_string())])
            .send()
            .await
            .source_raw_err(AppReason::VmRequestFailed, "wf vm instant query failed")
            .with_context(&ctx)?;
        let resp_body = resp
            .text()
            .await
            .source_raw_err(
                AppReason::VmResponseInvalid,
                "read wf vm instant query response body failed",
            )
            .with_context(&ctx)?;
        let data: VmQueryResp = serde_json::from_str(&resp_body).source_raw_err(
            AppReason::VmResponseInvalid,
            format!(
                "parse wf vm instant query response failed, body: {}",
                &resp_body[..resp_body.len().min(500)]
            ),
        )?;
        debug!(
            result_size = data.data.result.len(),
            "wf_repository.instant_query.success"
        );
        Ok(data
            .data
            .result
            .into_iter()
            .map(|item| VmSeriesValue {
                labels: item.metric,
                value: Self::parse_value(item.value[1].as_str().unwrap_or("0")),
                ts: item.value[0].as_f64().unwrap_or(0.0),
            })
            .collect())
    }

    async fn range_query(
        &self,
        promql: &str,
        start_unix: i64,
        end_unix: i64,
        step: &str,
    ) -> Result<Vec<VmRangeSeries>, AppError> {
        let _slot = self
            .query_slots
            .acquire()
            .await
            .expect("查询配额由仓储持有");
        let url = format!("{}/api/v1/query_range", self.base_url);
        let ctx = OperationContext::doing("wf_range_query")
            .with_field("url", url.clone())
            .with_field("promql", promql.to_string());
        let resp = self
            .client
            .get(&url)
            .query(&[
                ("query", promql),
                ("start", &start_unix.to_string()),
                ("end", &end_unix.to_string()),
                ("step", step),
            ])
            .send()
            .await
            .source_raw_err(AppReason::VmRequestFailed, "wf vm range query failed")
            .with_context(&ctx)?;
        let resp_body = resp
            .text()
            .await
            .source_raw_err(
                AppReason::VmResponseInvalid,
                "read wf vm range query response body failed",
            )
            .with_context(&ctx)?;
        let data: VmRangeResp = serde_json::from_str(&resp_body).source_raw_err(
            AppReason::VmResponseInvalid,
            format!(
                "parse wf vm range query response failed, body: {}",
                &resp_body[..resp_body.len().min(500)]
            ),
        )?;
        debug!(
            series_size = data.data.result.len(),
            "wf_repository.range_query.success"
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
                    .map(|v| {
                        (
                            v[0].as_f64().unwrap_or(0.0) as i64,
                            Self::parse_value(v[1].as_str().unwrap_or("0")),
                        )
                    })
                    .collect(),
            })
            .collect())
    }
}

// ── WfRepository trait 实现 ──
//
// 以下方法将领域查询映射为 PromQL，通过 VictoriaMetrics HTTP API 执行。
// instant_query 用于快照数据（/api/v1/query），range_query 用于时序数据（/api/v1/query_range）。

#[async_trait]
impl WfRepository for WfVmRepository {
    // ── 流水线概览 ──

    /// 长窗口 counter 按天切片累加；gauge / 计数类仍单次 instant。
    async fn fetch_pipeline(&self, query: &TimeRangeQuery) -> Result<WfPipelineResponse, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);
        let window_secs = (end - start).max(1) as f64;
        let at = end;

        let q_src_count =
            "count by(source_name) (max by(source_name) (wf_receive_total{source_name!=\"\"}))";
        let q_win_rows = "sum(wf_window_rows_total{window_name!=\"\"})";
        let q_win_mem = "sum(wf_window_memory_bytes{window_name!=\"\"})";
        let q_win_count =
            "count by(window_name) (max by(window_name) (wf_window_rows_total{window_name!=\"\"}))";
        let q_instances = "sum(wf_rule_instances_total{rule_name!=\"\"})";
        let q_e2e = "wf_event_e2e_latency_second_p99";
        let q_rule_count =
            "count by(rule_name) (max by(rule_name) (wf_rule_instances_total{rule_name!=\"\"}))";

        let (
            receive_rows,
            route_errs,
            win_rows,
            win_mem,
            win_late,
            match_incr,
            event_incr,
            instances,
            emitted,
            dispatch_failed,
            e2e,
            src_count,
            win_count,
            rule_count,
        ) = tokio::join!(
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_receive_total{{source_name!=\"\"}}[{w}]))")
            })),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_route_errors_total[{w}]))")
            })),
            Self::guard(self.instant_query(q_win_rows, at)),
            Self::guard(self.instant_query(q_win_mem, at)),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_window_late_total{{window_name!=\"\"}}[{w}]))")
            })),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_rule_matches_total{{rule_name!=\"\"}}[{w}]))")
            })),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_rule_events_total{{rule_name!=\"\"}}[{w}]))")
            })),
            Self::guard(self.instant_query(q_instances, at)),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_alert_emitted_total{{alert_name!=\"\"}}[{w}]))")
            })),
            Self::guard(self.query_sliced_sum(&slices, &[], |w| {
                format!("sum(increase_pure(wf_alert_dispatch_failed_total[{w}]))")
            })),
            Self::guard(self.instant_query(q_e2e, at)),
            Self::guard(self.instant_query(q_src_count, at)),
            Self::guard(self.instant_query(q_win_count, at)),
            Self::guard(self.instant_query(q_rule_count, at)),
        );

        let total_rows = Self::pick_metric_value(&receive_rows);
        let events = Self::pick_metric_value(&event_incr);
        let hit_rate = if events > 0.0 {
            Self::pick_metric_value(&match_incr) / events
        } else {
            0.0
        };

        Ok(WfPipelineResponse {
            generated_at: Utc::now().to_rfc3339(),
            receiver: WfPipelineReceiver {
                total_rows,
                rate_rows_per_sec: ((total_rows / window_secs) * 100.0).round() / 100.0,
                route_errors: Self::pick_metric_value(&route_errs),
                source_count: Self::count_series(&src_count),
            },
            window: WfPipelineWindow {
                window_count: Self::count_series(&win_count),
                total_rows: Self::pick_metric_value(&win_rows),
                total_memory_bytes: Self::pick_metric_value(&win_mem),
                late_dropped: Self::pick_metric_value(&win_late),
            },
            rule: WfPipelineRule {
                rule_count: Self::count_series(&rule_count),
                total_state_machines: Self::pick_metric_value(&instances),
                hit_rate_pct: (hit_rate * 10000.0).round() / 100.0,
                total_emitted: Self::pick_metric_value(&emitted),
                send_failed: Self::pick_metric_value(&dispatch_failed),
                e2e_p99_ms: (Self::pick_metric_value(&e2e) * 1000.0 * 100.0).round() / 100.0,
            },
        })
    }

    // ── 来源详情 ──

    /// 按 `source_name` + `source_type` 分组查询，附带各 source 的 `machine_name` 列表。
    async fn fetch_sources(&self, query: &TimeRangeQuery) -> Result<Vec<WfSourceItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);

        let (rows_series, errs_series, lag_series) = tokio::join!(
            Self::guard(self.query_sliced_sum(
                &slices,
                &["source_name", "source_type"],
                |w| {
                    format!(
                        "sum by (source_name, source_type) (increase_pure(wf_receive_total{{source_name!=\"\"}}[{w}]))"
                    )
                }
            )),
            Self::guard(self.query_sliced_sum(&slices, &["source_name"], |w| {
                format!(
                    "sum by (source_name) (increase_pure(wf_route_errors_total{{source_name!=\"\"}}[{w}]))"
                )
            })),
            Self::guard(self.query_sliced_max(&slices, &["source_name"], |w| {
                format!(
                    "max_over_time(sum by (source_name) (kafka_consumer_lag{{source_name!=\"\"}})[{w}])"
                )
            })),
        );

        let err_map: BTreeMap<&str, f64> = errs_series
            .iter()
            .filter_map(|s| Some((s.labels.get("source_name")?.as_str(), s.value)))
            .collect();

        let lag_map: BTreeMap<&str, f64> = lag_series
            .iter()
            .filter_map(|s| Some((s.labels.get("source_name")?.as_str(), s.value)))
            .collect();

        let items: Vec<WfSourceItem> = rows_series
            .iter()
            .map(|s| WfSourceItem {
                name: s.labels.get("source_name").cloned().unwrap_or_default(),
                source_type: s.labels.get("source_type").cloned().unwrap_or_default(),
                rows: s.value,
                route_errors: err_map
                    .get(
                        s.labels
                            .get("source_name")
                            .map(|v| v.as_str())
                            .unwrap_or(""),
                    )
                    .copied()
                    .unwrap_or(0.0),
                consumer_lag: lag_map
                    .get(
                        s.labels
                            .get("source_name")
                            .map(|v| v.as_str())
                            .unwrap_or(""),
                    )
                    .copied()
                    .unwrap_or(0.0),
                machines: vec![],
            })
            .collect();

        Ok(items)
    }

    // ── 设备维度 ──

    /// 一次查出 `(source_name, machine_name)` 增量，再在 Rust 侧汇总行数与活跃 source 数。
    async fn fetch_source_machines(
        &self,
        query: &TimeRangeQuery,
    ) -> Result<Vec<WfSourceMachineItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);
        let pairs = Self::guard(self.query_sliced_sum(
            &slices,
            &["source_name", "machine_name"],
            |w| {
                format!(
                    "sum by (source_name, machine_name) (increase_pure(wf_receive_total{{source_name!=\"\",machine_name!=\"\"}}[{w}]))"
                )
            },
        ))
        .await;

        let mut rows_map: BTreeMap<String, f64> = BTreeMap::new();
        let mut count_map: BTreeMap<String, u32> = BTreeMap::new();
        for s in &pairs {
            let Some(machine) = s.labels.get("machine_name").cloned() else {
                continue;
            };
            *rows_map.entry(machine.clone()).or_default() += s.value;
            *count_map.entry(machine).or_default() += 1;
        }

        Ok(rows_map
            .into_iter()
            .map(|(machine, rows)| WfSourceMachineItem {
                source_count: count_map.get(&machine).copied().unwrap_or(0),
                machine,
                rows,
                route_errors: 0.0,
            })
            .collect())
    }

    // ── 窗口详情 ──

    /// 四条查询分别获取 rows / memory / capacity / late，按 `window_name` 分组。
    async fn fetch_windows(&self, query: &TimeRangeQuery) -> Result<Vec<WfWindowItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);

        // last_over_time 按天切片后拼接，由代码按时间戳去重；late 按天求和。
        let (rows, mem, cap, late) = tokio::join!(
            Self::guard(self.query_sliced_collect(&slices, |w| {
                format!("last_over_time(wf_window_rows_total{{window_name!=\"\"}}[{w}])")
            })),
            Self::guard(self.query_sliced_collect(&slices, |w| {
                format!("last_over_time(wf_window_memory_bytes{{window_name!=\"\"}}[{w}])")
            })),
            Self::guard(self.query_sliced_collect(&slices, |w| {
                format!(
                    "last_over_time(wf_window_memory_capacity_bytes{{window_name!=\"\"}}[{w}])"
                )
            })),
            Self::guard(self.query_sliced_sum(&slices, &["window_name"], |w| {
                format!(
                    "sum by (window_name) (increase_pure(wf_window_late_total{{window_name!=\"\"}}[{w}]))"
                )
            })),
        );

        // 按 window_name 分组，取时间戳最新的值，去除重启产生的 stale 时间序列
        let rows_map = Self::pick_latest_by_window_name(&rows);
        let mem_map = Self::pick_latest_by_window_name(&mem);
        let cap_map = Self::pick_latest_by_window_name(&cap);
        let late_map: HashMap<&str, f64> = late
            .iter()
            .filter_map(|s| Some((s.labels.get("window_name")?.as_str(), s.value)))
            .collect();

        // 以 rows 窗口名称为基准（counter 最全），合并其余指标
        Ok(rows_map
            .into_iter()
            .map(|(name, rows_val)| WfWindowItem {
                memory_bytes: mem_map.get(name).copied().unwrap_or(0.0),
                capacity_bytes: cap_map.get(name).copied().unwrap_or(0.0),
                late_dropped: late_map.get(name).copied().unwrap_or(0.0),
                rows: rows_val,
                name: name.to_string(),
            })
            .collect())
    }

    // ── 告警详情 ──

    /// 告警产出（counter）、状态机实例数（gauge）、scope_key 分布，一次返回保证数据对齐。
    async fn fetch_rules(&self, query: &TimeRangeQuery) -> Result<Vec<WfRuleItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);
        let at = end;
        let q_instances = "sum by (rule_name) (wf_rule_instances_total{rule_name!=\"\"})";

        let (matched, emitted, instances, scopes) = tokio::join!(
            Self::guard(self.query_sliced_sum(&slices, &["rule_name"], |w| {
                format!(
                    "sum by (rule_name) (increase_pure(wf_rule_events_total{{rule_name!=\"\"}}[{w}]))"
                )
            })),
            Self::guard(self.query_sliced_sum(&slices, &["alert_name"], |w| {
                format!(
                    "sum by (alert_name) (increase_pure(wf_alert_emitted_total{{alert_name!=\"\"}}[{w}]))"
                )
            })),
            Self::guard(self.instant_query(q_instances, at)),
            Self::guard(self.query_sliced_sum(
                &slices,
                &["alert_name", "scope_key"],
                |w| {
                    format!(
                        "sum by (alert_name, scope_key) (increase_pure(wf_alert_emitted_total{{alert_name!=\"\",scope_key!=\"-\"}}[{w}]))"
                    )
                }
            )),
        );

        let matched_map: BTreeMap<&str, f64> = matched
            .iter()
            .filter_map(|f| Some((f.labels.get("rule_name")?.as_str(), f.value)))
            .collect();

        let inst_map: BTreeMap<&str, f64> = instances
            .iter()
            .filter_map(|s| Some((s.labels.get("rule_name")?.as_str(), s.value)))
            .collect();

        // 将 scope_key 数据按 alert_name 分组
        let mut scopes_map: BTreeMap<&str, Vec<WfStateMachineItem>> = BTreeMap::new();
        for s in &scopes {
            let alert_name = match s.labels.get("alert_name") {
                Some(n) => n.as_str(),
                None => continue,
            };
            let scope_key = match s.labels.get("scope_key") {
                Some(k) => k.clone(),
                None => continue,
            };
            scopes_map
                .entry(alert_name)
                .or_default()
                .push(WfStateMachineItem {
                    scope_key,
                    emitted: s.value,
                });
        }

        Ok(emitted
            .iter()
            .filter_map(|s| {
                let name = s.labels.get("alert_name")?.clone();
                Some(WfRuleItem {
                    matched: matched_map.get(name.as_str()).copied().unwrap_or(0.0),
                    instances: inst_map.get(name.as_str()).copied().unwrap_or(0.0),
                    emitted: s.value,
                    state_machines: scopes_map.remove(name.as_str()).unwrap_or_default(),
                    name,
                })
            })
            .collect())
    }

    /// 状态机实例告警分布：`scope_key` 分组，用于 hover popover。
    async fn fetch_state_machines(
        &self,
        query: &TimeRangeQuery,
        rule_name: &str,
    ) -> Result<Vec<WfStateMachineItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);
        let series = self
            .query_sliced_sum(&slices, &["scope_key"], |w| {
                format!(
                    "sum by (scope_key) (increase_pure(wf_alert_emitted_total{{alert_name=\"{rule_name}\",scope_key!=\"-\"}}[{w}]))"
                )
            })
            .await?;
        Ok(series
            .iter()
            .filter_map(|s| {
                Some(WfStateMachineItem {
                    scope_key: s.labels.get("scope_key")?.clone(),
                    emitted: s.value,
                })
            })
            .collect())
    }

    /// 一次查出 `(alert_name, machine_name)` 增量，再在 Rust 侧汇总产出与活跃规则数。
    async fn fetch_rule_machines(
        &self,
        query: &TimeRangeQuery,
    ) -> Result<Vec<WfRuleMachineItem>, AppError> {
        let (start, end) = Self::effective_query_range(query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let slices = snapshot_slice_bounds(start, end);
        let pairs = Self::guard(self.query_sliced_sum(
            &slices,
            &["alert_name", "machine_name"],
            |w| {
                format!(
                    "sum by (alert_name, machine_name) (increase_pure(wf_alert_emitted_total{{alert_name!=\"\",machine_name!=\"\"}}[{w}]))"
                )
            },
        ))
        .await;

        let mut emitted_map: BTreeMap<String, f64> = BTreeMap::new();
        let mut count_map: BTreeMap<String, u32> = BTreeMap::new();
        for s in &pairs {
            let Some(machine) = s.labels.get("machine_name").cloned() else {
                continue;
            };
            *emitted_map.entry(machine.clone()).or_default() += s.value;
            *count_map.entry(machine).or_default() += 1;
        }

        Ok(emitted_map
            .into_iter()
            .map(|(machine, emitted)| WfRuleMachineItem {
                rule_count: count_map.get(&machine).copied().unwrap_or(0),
                emitted,
                machine,
            })
            .collect())
    }

    // ── 时序数据 ──
    //
    // range_query 通过 `auto_step` 自适应计算步长，rate_window≥4×step 保证 PromQL rate() 不抖动。

    async fn fetch_timeseries_throughput(
        &self,
        ts: &WfTimeseriesQuery,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let (start, end) = Self::effective_query_range(&ts.query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let (step, rate_window, step_secs) = Self::auto_step(&ts.query, ts.max_data_points);
        let by_labels = if ts.group_by == "machine" {
            "machine_name"
        } else {
            "source_name"
        };
        let promql = format!(
            "sum by ({by_labels}) (rate(wf_receive_total{{source_name!=\"\"}}[{rate_window}]))"
        );
        let series = self.range_query(&promql, start, end, &step).await?;
        Ok(series
            .iter()
            .map(|s| {
                let name = s
                    .labels
                    .get(by_labels)
                    .cloned()
                    .unwrap_or_else(|| "unknown".into());
                let raw = Self::range_to_time_points(&s.values);
                NodeTimeSeries {
                    node_id: name,
                    log_rate_eps: align_points_to_grid(start, end, step_secs, raw, None),
                    log_count: vec![],
                    step_secs,
                    rate_window_secs: rate_window.trim_end_matches('s').parse().unwrap_or(0),
                }
            })
            .collect())
    }

    async fn fetch_timeseries_windows(
        &self,
        ts: &WfTimeseriesQuery,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let (start, end) = Self::effective_query_range(&ts.query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let (step, rate_window, step_secs) = Self::auto_step(&ts.query, ts.max_data_points);
        let metric = ts.metric.unwrap_or(WfWindowMetric::Rows);
        let promql = match metric {
            WfWindowMetric::Memory => {
                "sum by (window_name) (wf_window_memory_bytes{window_name!=\"\"})".to_string()
            }
            WfWindowMetric::Late => format!(
                "sum by (window_name) (rate(wf_window_late_total{{window_name!=\"\"}}[{rate_window}]))"
            ),
            WfWindowMetric::Rows => {
                "sum by (window_name) (wf_window_rows_total{window_name!=\"\"})".to_string()
            }
        };
        let series = self.range_query(&promql, start, end, &step).await?;
        Ok(series
            .iter()
            .map(|s| {
                let name = s
                    .labels
                    .get("window_name")
                    .cloned()
                    .unwrap_or_else(|| "unknown".into());
                let raw = Self::range_to_time_points(&s.values);
                NodeTimeSeries {
                    node_id: name,
                    log_rate_eps: align_points_to_grid(start, end, step_secs, raw, None),
                    log_count: vec![],
                    step_secs,
                    rate_window_secs: rate_window.trim_end_matches('s').parse().unwrap_or(0),
                }
            })
            .collect())
    }

    async fn fetch_timeseries_alerts(
        &self,
        ts: &WfTimeseriesQuery,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        let (start, end) = Self::effective_query_range(&ts.query).ok_or_else(|| {
            AppReason::InvalidTimeRange
                .to_err()
                .with_detail("invalid time range for wf query")
        })?;
        let (step, rate_window, step_secs) = Self::auto_step(&ts.query, ts.max_data_points);
        // 用 increase / window_secs 手动算速率，替代 rate()，避免 VM 对稀疏 counter 返回全零
        let rw_secs: f64 = rate_window.trim_end_matches('s').parse().unwrap_or(1.0);
        let is_matched = matches!(ts.alert_metric, Some(WfAlertMetrics::AlertMatched));
        let (metric, label_key, by_labels) = if is_matched {
            ("wf_rule_events_total", "rule_name", "rule_name")
        } else {
            let by = if ts.group_by == "machine" {
                "machine_name"
            } else {
                "alert_name"
            };
            ("wf_alert_emitted_total", "alert_name", by)
        };
        let promql = format!(
            "sum by ({by_labels}) (increase_pure({metric}{{{label_key}!=\"\"}}[{rate_window}]) / {rw_secs})"
        );
        let series = self.range_query(&promql, start, end, &step).await?;
        Ok(series
            .iter()
            .map(|s| {
                let name = s
                    .labels
                    .get(by_labels)
                    .cloned()
                    .unwrap_or_else(|| "unknown".into());
                let raw = Self::range_to_time_points(&s.values);
                NodeTimeSeries {
                    node_id: name,
                    log_rate_eps: align_points_to_grid(start, end, step_secs, raw, None),
                    log_count: vec![],
                    step_secs,
                    rate_window_secs: rate_window.trim_end_matches('s').parse().unwrap_or(0),
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::TimeRangeQuery;
    use actix_web::{App, HttpResponse, HttpServer, web};
    use std::sync::Mutex;

    type CallLog = web::Data<Mutex<Vec<HashMap<String, String>>>>;

    async fn mock_query(
        handler: impl Fn(HashMap<String, String>, usize) -> HttpResponse + Clone + Send + Sync + 'static,
    ) -> (WfVmRepository, actix_web::dev::ServerHandle, CallLog) {
        let calls = CallLog::new(Mutex::new(Vec::new()));
        let records = calls.clone();
        let server = HttpServer::new(move || {
            let handler = handler.clone();
            App::new().app_data(records.clone()).route(
                "/api/v1/query",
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
        let repo = WfVmRepository::new(format!("http://{}", server.addrs()[0]));
        let server = server.run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        (repo, handle, calls)
    }

    /// 配额用尽时，两类查询都必须在发 HTTP 请求前等待。
    #[tokio::test]
    async fn instant_and_range_queries_share_slots() {
        let repo = WfVmRepository::new("http://127.0.0.1:0");
        let _held = repo.query_slots.acquire_many(4).await.unwrap();
        let instant = repo.instant_query("up", 10);
        let range = repo.range_query("up", 0, 10, "1s");
        tokio::pin!(instant, range);
        tokio::select! {
            biased;
            _ = &mut instant => panic!("即时查询绕过并发限制"),
            _ = &mut range => panic!("时序查询绕过并发限制"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(repo.query_slots.available_permits(), 0);
    }

    /// 7 天来源快照按天切片，窗口为 86400s，跨片增量求和。
    #[actix_web::test]
    async fn source_snapshot_slices_week_and_sums() {
        let (repo, handle, calls) = mock_query(|p, _| {
            let rows = if p["query"].contains("wf_receive_total") {
                serde_json::json!([{"metric":{"source_name":"s1","source_type":"kafka"},"value":[0,"10"]}])
            } else {
                serde_json::json!([])
            };
            HttpResponse::Ok().json(serde_json::json!({"data":{"result":rows}}))
        })
        .await;
        let range = TimeRangeQuery::new("2026-12-01T00:00:00Z", "2026-12-08T00:00:00Z").unwrap();
        let items = repo.fetch_sources(&range).await.unwrap();
        handle.stop(false).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].rows, 70.0);
        let log = calls.lock().unwrap();
        let receive_calls: Vec<_> = log
            .iter()
            .filter(|c| c["query"].contains("wf_receive_total"))
            .collect();
        assert_eq!(receive_calls.len(), 7);
        for call in receive_calls {
            assert!(call["query"].contains("[86400s]"));
            assert!(!call["query"].contains("[604800s]"));
        }
    }
}
