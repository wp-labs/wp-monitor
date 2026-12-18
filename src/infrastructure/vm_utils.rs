use crate::domain::model::TimePoint;
use chrono::Utc;
use std::collections::{BTreeMap, HashMap};

pub(crate) fn ts_to_rfc3339(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| Utc::now().to_rfc3339())
}

/// 快照增量按至多一天一片切分，短窗口保持单片。
/// wparse / wfusion 共用，避免长窗口 `increase([...])` 一次扫整周。
pub(crate) fn snapshot_slice_bounds(start: i64, end: i64) -> Vec<(i64, i64)> {
    if end <= start {
        return Vec::new();
    }
    const MAX_SPAN_SECS: i64 = 86_400;
    let mut bounds = Vec::new();
    let mut left = start;
    while left < end {
        let right = (left + MAX_SPAN_SECS).min(end);
        bounds.push((left, right));
        left = right;
    }
    bounds
}

/// 只取业务指定的标签构造合并键，忽略返回中的其它标签。
/// `label_names` 为空时表示全局标量，所有行并入同一键。
pub(crate) fn series_label_key(
    labels: &HashMap<String, String>,
    label_names: &[&str],
) -> Vec<(String, String)> {
    let mut names = label_names.to_vec();
    names.sort_unstable();
    names
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                labels.get(name).cloned().unwrap_or_default(),
            )
        })
        .collect()
}

/// 跨时间片合并 instant 结果时的聚合方式。
#[derive(Clone, Copy)]
pub(crate) enum SliceFoldOp {
    Sum,
    Max,
}

/// 将一批 `(labels, value)` 按指定业务标签并入累加器。
pub(crate) fn fold_instant_rows(
    acc: &mut HashMap<Vec<(String, String)>, f64>,
    rows: impl IntoIterator<Item = (HashMap<String, String>, f64)>,
    label_names: &[&str],
    op: SliceFoldOp,
) {
    for (labels, value) in rows {
        let key = series_label_key(&labels, label_names);
        match op {
            SliceFoldOp::Sum => *acc.entry(key).or_default() += value,
            SliceFoldOp::Max => {
                let entry = acc.entry(key).or_insert(f64::NEG_INFINITY);
                *entry = entry.max(value);
            }
        }
    }
}

/// 取出合并结果；Max 模式下丢弃非有限值。
pub(crate) fn take_folded_rows(
    acc: HashMap<Vec<(String, String)>, f64>,
    op: SliceFoldOp,
) -> Vec<(HashMap<String, String>, f64)> {
    acc.into_iter()
        .filter(|(_, value)| match op {
            SliceFoldOp::Sum => true,
            SliceFoldOp::Max => value.is_finite(),
        })
        .map(|(label_pairs, value)| (label_pairs.into_iter().collect(), value))
        .collect()
}

/// 将 VM 原始点对齐到统一时间网格，空缺位置填入 fill_value。
pub(crate) fn align_points_to_grid(
    start: i64,
    end: i64,
    step_secs: i64,
    points: Vec<TimePoint>,
    fill_value: Option<f64>,
) -> Vec<TimePoint> {
    if start > end || step_secs <= 0 {
        return Vec::new();
    }
    if points.is_empty() {
        return vec![
            TimePoint {
                ts: ts_to_rfc3339(start),
                value: fill_value,
            },
            TimePoint {
                ts: ts_to_rfc3339(end),
                value: fill_value,
            },
        ];
    }
    let point_map = points
        .into_iter()
        .filter_map(|point| {
            let ts = chrono::DateTime::parse_from_rfc3339(&point.ts)
                .ok()?
                .timestamp();
            Some((ts, point))
        })
        .collect::<BTreeMap<_, _>>();
    let Some((&first_real_ts, _)) = point_map.first_key_value() else {
        return Vec::new();
    };
    let start_ts_str = ts_to_rfc3339(start);
    let end_ts_str = ts_to_rfc3339(end);
    let phase_offset = (first_real_ts - start).rem_euclid(step_secs);
    let mut ts = start + phase_offset;
    if ts > first_real_ts {
        ts -= step_secs;
    }
    let mut out = Vec::new();
    while ts <= end {
        if ts >= start {
            if let Some(point) = point_map.get(&ts) {
                out.push(point.clone());
            } else {
                out.push(TimePoint {
                    ts: ts_to_rfc3339(ts),
                    value: fill_value,
                });
            }
        }
        ts += step_secs;
    }
    if out.first().map(|p| p.ts.as_str()) != Some(start_ts_str.as_str()) {
        out.insert(
            0,
            TimePoint {
                ts: start_ts_str,
                value: fill_value,
            },
        );
    }
    if out.last().map(|p| p.ts.as_str()) != Some(end_ts_str.as_str()) {
        out.push(TimePoint {
            ts: end_ts_str,
            value: fill_value,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{series_label_key, snapshot_slice_bounds};
    use std::collections::HashMap;

    #[test]
    fn snapshot_slice_bounds_split_week_and_keep_short_ranges() {
        let week = snapshot_slice_bounds(0, 7 * 86_400);
        assert_eq!(week.len(), 7);
        assert_eq!(week[0], (0, 86_400));
        assert_eq!(week[6], (6 * 86_400, 7 * 86_400));
        assert_eq!(snapshot_slice_bounds(100, 3_700), vec![(100, 3_700)]);
        assert_eq!(
            snapshot_slice_bounds(0, 86_400 + 3_600),
            vec![(0, 86_400), (86_400, 90_000)]
        );
    }

    #[test]
    fn series_label_key_keeps_only_requested_labels() {
        let labels = HashMap::from([
            ("source_name".into(), "a".into()),
            ("unused".into(), "x".into()),
            ("source_type".into(), "tcp".into()),
        ]);
        assert_eq!(
            series_label_key(&labels, &["source_type", "source_name"]),
            vec![
                ("source_name".into(), "a".into()),
                ("source_type".into(), "tcp".into()),
            ]
        );
        assert!(series_label_key(&labels, &[]).is_empty());
    }
}
