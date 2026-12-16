use crate::application::miss_service::MissSource;
use crate::domain::layer_metrics::LayerMetrics;
use crate::domain::miss_repository::MissRepository;
use crate::domain::model::{
    LayerSnapshot, LayerVersions, LayersMetricsResponse, MetricsSnapshot, MissNode, NodeDetail,
    NodeMetricsItem, NodeTimeSeries, SnapshotMeta, TimeRangeQuery,
};
use crate::domain::vm_repository::{
    PackageFilter, TimeSeriesMetricMode, VmRepository, VmSnapshotData,
};
use crate::shared::config::AppConfig;
use crate::shared::error::{AppError, AppReason};
use crate::shared::hash::stable_hash_json;
use chrono::{DateTime, FixedOffset, Utc};
use orion_error::UnifiedReason;
use orion_error::conversion::ToStructError;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, warn};

/// 只比较结构字段。父子节点分别排序，避免 VM 返回顺序或采集时间触发整图刷新。
fn topology_versions(data: &VmSnapshotData) -> LayerVersions {
    let mut sources = data
        .sources
        .iter()
        .map(|s| (&s.id, &s.name, &s.protocol))
        .collect::<Vec<_>>();
    let mut parses = data
        .parses
        .iter()
        .map(|p| {
            let mut rules = p.logs.iter().map(|l| (&l.id, &l.name)).collect::<Vec<_>>();
            rules.sort_unstable();
            (&p.id, &p.package_name, rules)
        })
        .collect::<Vec<_>>();
    let mut sinks = data
        .sinks
        .iter()
        .map(|g| {
            let mut nodes = g
                .sinks
                .iter()
                .map(|s| (&s.id, &s.sink_name))
                .collect::<Vec<_>>();
            nodes.sort_unstable();
            (&g.id, &g.sink_group, nodes)
        })
        .collect::<Vec<_>>();
    sources.sort_unstable();
    parses.sort_unstable();
    sinks.sort_unstable();
    LayerVersions {
        source_version: stable_hash_json(&sources),
        parse_version: stable_hash_json(&parses),
        sink_version: stable_hash_json(&sinks),
    }
}

#[derive(Debug, Clone)]
struct CachedSourceNode {
    id: String,
    name: String,
    protocol: String,
}

#[derive(Debug, Clone)]
struct CachedLogNode {
    id: String,
    name: String,
}

#[derive(Debug, Clone)]
struct CachedParseNode {
    id: String,
    package_name: String,
    logs: Vec<CachedLogNode>,
}

#[derive(Debug, Clone)]
struct CachedSinkLeafNode {
    id: String,
    sink_group: String,
    sink_name: String,
}

#[derive(Debug, Clone)]
struct CachedSinkGroupNode {
    id: String,
    sink_group: String,
    sinks: Vec<CachedSinkLeafNode>,
}

#[derive(Debug, Default)]
struct LayerNodeCache {
    sources: Vec<CachedSourceNode>,
    parses: Vec<CachedParseNode>,
    sinks: Vec<CachedSinkGroupNode>,
}

impl LayerNodeCache {
    fn upsert_from_snapshot(&mut self, data: &VmSnapshotData) {
        for s in &data.sources {
            if self.sources.iter().all(|x| x.id != s.id) {
                self.sources.push(CachedSourceNode {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    protocol: s.protocol.clone(),
                });
            }
        }

        for p in &data.parses {
            if let Some(existing) = self.parses.iter_mut().find(|x| x.id == p.id) {
                if existing.package_name.is_empty() && !p.package_name.is_empty() {
                    existing.package_name = p.package_name.clone();
                }
                for l in &p.logs {
                    if existing.logs.iter().all(|x| x.id != l.id) {
                        existing.logs.push(CachedLogNode {
                            id: l.id.clone(),
                            name: l.name.clone(),
                        });
                    }
                }
            } else {
                self.parses.push(CachedParseNode {
                    id: p.id.clone(),
                    package_name: p.package_name.clone(),
                    logs: p
                        .logs
                        .iter()
                        .map(|l| CachedLogNode {
                            id: l.id.clone(),
                            name: l.name.clone(),
                        })
                        .collect(),
                });
            }
        }

        for g in &data.sinks {
            if let Some(existing) = self.sinks.iter_mut().find(|x| x.id == g.id) {
                if existing.sink_group.is_empty() && !g.sink_group.is_empty() {
                    existing.sink_group = g.sink_group.clone();
                }
                for s in &g.sinks {
                    if existing.sinks.iter().all(|x| x.id != s.id) {
                        existing.sinks.push(CachedSinkLeafNode {
                            id: s.id.clone(),
                            sink_group: s.sink_group.clone(),
                            sink_name: s.sink_name.clone(),
                        });
                    }
                }
            } else {
                self.sinks.push(CachedSinkGroupNode {
                    id: g.id.clone(),
                    sink_group: g.sink_group.clone(),
                    sinks: g
                        .sinks
                        .iter()
                        .map(|s| CachedSinkLeafNode {
                            id: s.id.clone(),
                            sink_group: s.sink_group.clone(),
                            sink_name: s.sink_name.clone(),
                        })
                        .collect(),
                });
            }
        }
    }

    fn merge_snapshot(&self, data: VmSnapshotData) -> VmSnapshotData {
        let collected_at = Utc::now().to_rfc3339();
        let zero_metrics = || MetricsSnapshot {
            log_rate_eps: 0.0,
            log_count: 0,
            collected_at: collected_at.clone(),
        };

        let mut source_map = data
            .sources
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect::<HashMap<_, _>>();
        let sources = self
            .sources
            .iter()
            .map(|cached| {
                source_map
                    .remove(&cached.id)
                    .unwrap_or_else(|| crate::domain::model::SourceNode {
                        id: cached.id.clone(),
                        name: cached.name.clone(),
                        protocol: cached.protocol.clone(),
                        metrics: zero_metrics(),
                    })
            })
            .collect::<Vec<_>>();

        let mut parse_map = data
            .parses
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect::<HashMap<_, _>>();
        let parses = self
            .parses
            .iter()
            .map(|cached_pkg| {
                if let Some(mut curr_pkg) = parse_map.remove(&cached_pkg.id) {
                    let mut curr_log_map = curr_pkg
                        .logs
                        .into_iter()
                        .map(|l| (l.id.clone(), l))
                        .collect::<HashMap<_, _>>();
                    let logs = cached_pkg
                        .logs
                        .iter()
                        .map(|cached_log| {
                            curr_log_map.remove(&cached_log.id).unwrap_or_else(|| {
                                crate::domain::model::LogTypeNode {
                                    id: cached_log.id.clone(),
                                    name: cached_log.name.clone(),
                                    metrics: zero_metrics(),
                                }
                            })
                        })
                        .collect::<Vec<_>>();
                    curr_pkg.logs = logs;
                    curr_pkg
                } else {
                    crate::domain::model::ParseNode {
                        id: cached_pkg.id.clone(),
                        package_name: cached_pkg.package_name.clone(),
                        metrics: zero_metrics(),
                        logs: cached_pkg
                            .logs
                            .iter()
                            .map(|cached_log| crate::domain::model::LogTypeNode {
                                id: cached_log.id.clone(),
                                name: cached_log.name.clone(),
                                metrics: zero_metrics(),
                            })
                            .collect(),
                    }
                }
            })
            .collect::<Vec<_>>();

        let mut sink_group_map = data
            .sinks
            .into_iter()
            .map(|g| (g.id.clone(), g))
            .collect::<HashMap<_, _>>();
        let sinks = self
            .sinks
            .iter()
            .map(|cached_group| {
                if let Some(mut curr_group) = sink_group_map.remove(&cached_group.id) {
                    let mut curr_sink_map = curr_group
                        .sinks
                        .into_iter()
                        .map(|s| (s.id.clone(), s))
                        .collect::<HashMap<_, _>>();
                    let sink_nodes = cached_group
                        .sinks
                        .iter()
                        .map(|cached_sink| {
                            curr_sink_map.remove(&cached_sink.id).unwrap_or_else(|| {
                                crate::domain::model::SinkLeafNode {
                                    id: cached_sink.id.clone(),
                                    sink_group: cached_sink.sink_group.clone(),
                                    sink_name: cached_sink.sink_name.clone(),
                                    metrics: zero_metrics(),
                                }
                            })
                        })
                        .collect::<Vec<_>>();
                    curr_group.sinks = sink_nodes;
                    curr_group
                } else {
                    crate::domain::model::SinkGroupNode {
                        id: cached_group.id.clone(),
                        sink_group: cached_group.sink_group.clone(),
                        metrics: zero_metrics(),
                        sinks: cached_group
                            .sinks
                            .iter()
                            .map(|cached_sink| crate::domain::model::SinkLeafNode {
                                id: cached_sink.id.clone(),
                                sink_group: cached_sink.sink_group.clone(),
                                sink_name: cached_sink.sink_name.clone(),
                                metrics: zero_metrics(),
                            })
                            .collect(),
                    }
                }
            })
            .collect::<Vec<_>>();

        VmSnapshotData {
            sources,
            parses,
            sinks,
            sys_metrics: data.sys_metrics,
        }
    }
}

/// 应用服务层：
/// - 负责把基础设施层拿到的原始数据组装成接口响应模型；
/// - 负责少量业务编排（版本号、固定 MISS、节点明细查找等）；
/// - 不直接关心 HTTP/PromQL 细节。
pub struct LayerService {
    vm_repo: Arc<dyn VmRepository>,
    file_miss_repo: Option<Arc<dyn MissRepository>>,
    vlog_miss_repo: Option<Arc<dyn MissRepository>>,
    config: AppConfig,
    node_cache: RwLock<LayerNodeCache>,
}

impl LayerService {
    /// 通过依赖注入方式接入 VM 仓储抽象，便于后续替换实现/测试。
    pub fn new(
        vm_repo: Arc<dyn VmRepository>,
        file_miss_repo: Option<Arc<dyn MissRepository>>,
        vlog_miss_repo: Option<Arc<dyn MissRepository>>,
        config: AppConfig,
    ) -> Self {
        Self {
            vm_repo,
            file_miss_repo,
            vlog_miss_repo,
            config,
            node_cache: RwLock::new(LayerNodeCache::default()),
        }
    }

    fn resolve_miss_repo(&self, source: MissSource) -> Result<&Arc<dyn MissRepository>, AppError> {
        match source {
            MissSource::File => self.file_miss_repo.as_ref().ok_or_else(|| {
                AppReason::ConfigNotFound
                    .to_err()
                    .with_detail("file miss source not configured")
            }),
            MissSource::Vlog => self.vlog_miss_repo.as_ref().ok_or_else(|| {
                AppReason::ConfigNotFound
                    .to_err()
                    .with_detail("vlog miss source not configured")
            }),
        }
    }

    fn available_miss_sources(&self) -> Vec<String> {
        let mut sources = Vec::new();
        if self.file_miss_repo.is_some() {
            sources.push("file".to_string());
        }
        if self.vlog_miss_repo.is_some() {
            sources.push("vlog".to_string());
        }
        sources
    }

    async fn merge_snapshot_with_cache(&self, snapshot_data: VmSnapshotData) -> VmSnapshotData {
        let mut cache = self.node_cache.write().await;
        cache.upsert_from_snapshot(&snapshot_data);
        cache.merge_snapshot(snapshot_data)
    }

    /// 获取全量分层快照。
    /// 返回内容包括：source/parse/sink/miss/sys_metrics + meta。
    pub async fn get_layers_snapshot(
        &self,
        query: TimeRangeQuery,
        filters: Option<Vec<PackageFilter>>,
        miss_source: MissSource,
    ) -> Result<LayerSnapshot, AppError> {
        debug!(
            start_time = %query.start_time,
            end_time = %query.end_time,
            "layer_service.layers_snapshot.start"
        );
        // 有过滤条件时只返回 VM 实际查到的数据，避免缓存填零导致前端震荡。
        let filters_active = filters.as_ref().is_some_and(|f| !f.is_empty());
        let raw_snapshot = self.vm_repo.fetch_snapshot_data(&query, filters).await?;

        let snapshot_data = if filters_active {
            let mut cache = self.node_cache.write().await;
            cache.upsert_from_snapshot(&raw_snapshot);
            raw_snapshot
        } else {
            self.merge_snapshot_with_cache(raw_snapshot).await
        };

        let versions = topology_versions(&snapshot_data);

        let meta = SnapshotMeta {
            generated_at: Utc::now().to_rfc3339(),
            layer_versions: versions,
            start_time: query.start_time.to_rfc3339(),
            end_time: query.end_time.to_rfc3339(),
        };

        // MISS 节点总量走 MissRepository（VictoriaLogs），不走 VictoriaMetrics。
        let miss_repo = self.resolve_miss_repo(miss_source)?;
        let miss_count = miss_repo.count_total().await?;
        let miss_metrics = MetricsSnapshot {
            log_rate_eps: 0.0,
            log_count: miss_count,
            collected_at: Utc::now().to_rfc3339(),
        };
        let available_sources = self.available_miss_sources();
        debug!(
            source_count = snapshot_data.sources.len(),
            parse_count = snapshot_data.parses.len(),
            sink_group_count = snapshot_data.sinks.len(),
            miss_count = miss_count,
            "layer_service.layers_snapshot.success"
        );

        Ok(LayerSnapshot {
            meta,
            sources: snapshot_data.sources,
            parses: snapshot_data.parses,
            sinks: snapshot_data.sinks,
            miss: MissNode {
                id: "miss".to_string(),
                name: "MISS".to_string(),
                metrics: miss_metrics,
                available_sources,
            },
            sys_metrics: snapshot_data.sys_metrics,
        })
    }

    /// 获取节点指标快照（用于前端高频轮询，仅刷新数值）。
    /// 支持按 node_ids 过滤，减少无关数据传输。
    pub async fn get_layers_metrics(
        &self,
        query: TimeRangeQuery,
        node_ids: Option<Vec<String>>,
        filters: Option<Vec<PackageFilter>>,
        miss_source: MissSource,
    ) -> Result<LayersMetricsResponse, AppError> {
        let snapshot = self
            .get_layers_snapshot(query, filters, miss_source)
            .await?;

        let mut items = Vec::new();

        for s in &snapshot.sources {
            items.push(NodeMetricsItem {
                node_id: s.id.clone(),
                metrics: s.metrics.clone(),
            });
        }
        for p in &snapshot.parses {
            items.push(NodeMetricsItem {
                node_id: p.id.clone(),
                metrics: p.metrics.clone(),
            });
            for l in &p.logs {
                items.push(NodeMetricsItem {
                    node_id: l.id.clone(),
                    metrics: l.metrics.clone(),
                });
            }
        }
        for g in &snapshot.sinks {
            items.push(NodeMetricsItem {
                node_id: g.id.clone(),
                metrics: g.metrics.clone(),
            });
            for s in &g.sinks {
                items.push(NodeMetricsItem {
                    node_id: s.id.clone(),
                    metrics: s.metrics.clone(),
                });
            }
        }
        items.push(NodeMetricsItem {
            node_id: snapshot.miss.id.clone(),
            metrics: snapshot.miss.metrics.clone(),
        });

        // 仅返回前端关注的节点。
        if let Some(ids) = node_ids {
            let filter_size = ids.len();
            items.retain(|i| ids.iter().any(|id| id == &i.node_id));
            debug!(
                filter_size = filter_size,
                result_size = items.len(),
                "layer_service.layers_metrics.filtered"
            );
        } else {
            debug!(
                result_size = items.len(),
                "layer_service.layers_metrics.full"
            );
        }

        Ok(LayersMetricsResponse {
            generated_at: Utc::now().to_rfc3339(),
            items,
            layer_versions: snapshot.meta.layer_versions,
        })
    }

    /// 获取节点详情（source/package/log/sink_group/sink/miss）。
    /// 当前实现策略：先基于同时间窗口取全快照，再在内存中定位节点。
    pub async fn get_node_detail(
        &self,
        node_id: &str,
        query: TimeRangeQuery,
        miss_source: MissSource,
    ) -> Result<NodeDetail, AppError> {
        debug!(node_id = %node_id, "layer_service.node_detail.start");

        if node_id == "miss" {
            let miss_repo = self.resolve_miss_repo(miss_source)?;
            let miss_count = miss_repo.count_total().await?;
            debug!(node_id = %node_id, "layer_service.node_detail.miss");
            return Ok(NodeDetail {
                id: "miss".to_string(),
                name: "MISS".to_string(),
                node_type: "miss".to_string(),
                package_name: None,
                metrics: MetricsSnapshot {
                    log_rate_eps: 0.0,
                    log_count: miss_count,
                    collected_at: Utc::now().to_rfc3339(),
                },
            });
        }

        let snapshot = self
            .get_layers_snapshot(query.clone(), None, miss_source)
            .await?;
        if let Some(detail) =
            snapshot
                .sources
                .iter()
                .find(|s| s.id == node_id)
                .map(|s| NodeDetail {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    node_type: "source".to_string(),
                    package_name: None,
                    metrics: s.metrics.clone(),
                })
        {
            return Ok(detail);
        }

        if let Some(detail) = snapshot.parses.iter().find_map(|p| {
            if p.id == node_id {
                return Some(NodeDetail {
                    id: p.id.clone(),
                    name: p.package_name.clone(),
                    node_type: "package".to_string(),
                    package_name: None,
                    metrics: p.metrics.clone(),
                });
            }
            p.logs.iter().find(|l| l.id == node_id).map(|l| NodeDetail {
                id: l.id.clone(),
                name: l.name.clone(),
                node_type: "log_type".to_string(),
                package_name: Some(p.package_name.clone()),
                metrics: l.metrics.clone(),
            })
        }) {
            return Ok(detail);
        }

        if let Some(detail) = snapshot.sinks.iter().find_map(|g| {
            if g.id == node_id {
                return Some(NodeDetail {
                    id: g.id.clone(),
                    name: g.sink_group.clone(),
                    node_type: "sink_group".to_string(),
                    package_name: None,
                    metrics: g.metrics.clone(),
                });
            }
            g.sinks
                .iter()
                .find(|s| s.id == node_id)
                .map(|s| NodeDetail {
                    id: s.id.clone(),
                    name: s.sink_name.clone(),
                    node_type: "sink".to_string(),
                    package_name: None,
                    metrics: s.metrics.clone(),
                })
        }) {
            return Ok(detail);
        }

        // 未命中任何已知节点时，返回 unknown（不抛错，保证接口稳定）。
        warn!(node_id = %node_id, "layer_service.node_detail.unknown");
        Ok(NodeDetail {
            id: node_id.to_string(),
            name: node_id.to_string(),
            node_type: "unknown".to_string(),
            package_name: None,
            metrics: MetricsSnapshot {
                log_rate_eps: 0.0,
                log_count: 0,
                collected_at: Utc::now().to_rfc3339(),
            },
        })
    }

    /// 获取单节点时间序列。
    /// - MISS 在当前版本返回空序列；
    /// - 其它节点委托给 VM 仓储按 node_id 解析并查询。
    pub async fn get_node_timeseries(
        &self,
        node_id: &str,
        query: TimeRangeQuery,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<NodeTimeSeries, AppError> {
        if node_id == "miss" {
            debug!(node_id = %node_id, "layer_service.node_timeseries.miss_empty");
            return Ok(NodeTimeSeries {
                node_id: "miss".to_string(),
                log_rate_eps: Vec::new(),
                log_count: Vec::new(),
                step_secs: 0,
                rate_window_secs: 0,
            });
        }
        debug!(
            node_id = %node_id,
            "layer_service.node_timeseries.start"
        );
        self.vm_repo
            .fetch_node_timeseries(node_id, &query, max_data_points, metric_mode)
            .await
    }

    pub async fn get_packages_timeseries(
        &self,
        query: TimeRangeQuery,
        max_data_points: Option<usize>,
        filters: Vec<PackageFilter>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        // 传递原始值，PromQL 转义由基础设施层负责。
        let pairs: Vec<(String, String)> = filters
            .iter()
            .filter_map(|f| {
                if f.rule_names.is_empty() {
                    return None;
                }
                let rule_regex = f.rule_names.join("|");
                Some((f.package_name.clone(), rule_regex))
            })
            .collect();

        if pairs.is_empty() {
            return Ok(Vec::new());
        }

        let timeseries = self
            .vm_repo
            .fetch_packages_timeseries(&query, &pairs, max_data_points, metric_mode)
            .await?;

        Ok(timeseries)
    }

    /// 获取 parse 层节点时间序列。
    pub async fn get_parse_timeseries(
        &self,
        query: TimeRangeQuery,
        package_name: Vec<String>,
        rule_name: Vec<String>,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        // 传递原始值，PromQL 转义由基础设施层负责。
        let package_name = package_name.join("|");
        let rule_name = rule_name.join("|");
        let timeseries = self
            .vm_repo
            .fetch_parse_timeseries(
                &query,
                &package_name,
                &rule_name,
                max_data_points,
                metric_mode,
            )
            .await?;
        Ok(timeseries)
    }

    /// 获取 source 层节点时间序列。
    pub async fn get_source_timeseries(
        &self,
        query: TimeRangeQuery,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        self.vm_repo
            .fetch_source_timeseries(&query, max_data_points, metric_mode)
            .await
    }

    /// 获取 sink 层（可按 sink_group 过滤）时间序列。
    pub async fn get_sink_timeseries(
        &self,
        query: TimeRangeQuery,
        sink_group: Option<String>,
        max_data_points: Option<usize>,
        metric_mode: TimeSeriesMetricMode,
    ) -> Result<Vec<NodeTimeSeries>, AppError> {
        self.vm_repo
            .fetch_sink_timeseries(&query, sink_group.as_deref(), max_data_points, metric_mode)
            .await
    }

    /// 返回前端初始化配置（从配置文件读取结果回传）。
    pub async fn get_meta_config(&self) -> serde_json::Value {
        serde_json::json!({
          "vm_base_url": self.config.vm_base_url
        })
    }

    pub async fn get_layer_metrics(&self, tenant_id: &str) -> Result<LayerMetrics, AppError> {
        let current_time = DateTime::<FixedOffset>::from(Utc::now());
        let current_day_time = current_time
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .ok_or(AppReason::General(UnifiedReason::ValidationError))?;
        let today_query = TimeRangeQuery {
            start_time: current_day_time
                .and_utc()
                .with_timezone(current_time.offset()),
            end_time: current_time,
        };
        let last_minute_query = TimeRangeQuery {
            start_time: current_time - chrono::Duration::minutes(1),
            end_time: current_time,
        };
        self.vm_repo
            .get_layer_metrics(&today_query, &last_minute_query, tenant_id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::{
        LogTypeNode, ParseNode, SinkGroupNode, SinkLeafNode, SourceNode, SysMetrics,
    };

    #[test]
    fn versions_ignore_metrics_and_order_but_detect_structure_changes() {
        let metrics = MetricsSnapshot {
            log_rate_eps: 1.0,
            log_count: 1,
            collected_at: "t1".into(),
        };
        let mut data = VmSnapshotData {
            sources: vec![SourceNode {
                id: "s".into(),
                name: "in".into(),
                protocol: "tcp".into(),
                metrics: metrics.clone(),
            }],
            parses: vec![ParseNode {
                id: "p".into(),
                package_name: "pkg".into(),
                metrics: metrics.clone(),
                logs: ["a", "b"]
                    .into_iter()
                    .map(|name| LogTypeNode {
                        id: name.into(),
                        name: name.into(),
                        metrics: metrics.clone(),
                    })
                    .collect(),
            }],
            sinks: vec![SinkGroupNode {
                id: "g".into(),
                sink_group: "out".into(),
                metrics: metrics.clone(),
                sinks: vec![SinkLeafNode {
                    id: "n".into(),
                    sink_group: "out".into(),
                    sink_name: "node".into(),
                    metrics,
                }],
            }],
            sys_metrics: SysMetrics {
                cpu_usage_pct: 0.0,
                memory_used_mb: 0,
            },
        };
        let before = topology_versions(&data);
        data.sources[0].metrics.collected_at = "t2".into();
        data.parses[0].logs.reverse();
        data.parses[0].logs[0].metrics.log_count = 99;
        data.sinks[0].sinks[0].metrics.log_rate_eps = 2.0;
        let after = topology_versions(&data);
        assert_eq!(before.source_version, after.source_version);
        assert_eq!(before.parse_version, after.parse_version);
        assert_eq!(before.sink_version, after.sink_version);
        data.sources[0].name.push('2');
        data.parses[0].logs.pop();
        data.sinks[0].sinks.clear();
        let changed = topology_versions(&data);
        assert_ne!(before.source_version, changed.source_version);
        assert_ne!(before.parse_version, changed.parse_version);
        assert_ne!(before.sink_version, changed.sink_version);
    }
}
