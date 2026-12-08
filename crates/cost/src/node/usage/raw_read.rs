//! One read of raw rows without predicates, by a query-time `Scan` or from raw
//! rows kept at ingestion time ([`RepeatedRead`](crate::measured::RepeatedRead)).

use asap_types::ir::schema::{DataType, FieldDataType, Schema};

use crate::measured::{FilteredRead, UnitPrice};
use crate::node::operations_per_unit::expected_distinct_values;

/// What one read of raw rows reads.
pub(super) struct RawRead {
    pub(super) rows: u64,
    /// The rate its rows arrive at; `None` when unknown: every row is new.
    pub(super) rows_per_ms: Option<f64>,
    /// Reads per second.
    pub(super) per_second: f64,
    /// The source's series; `None` when unknown: one per row.
    pub(super) series: Option<u64>,
    pub(super) label_columns: usize,
}

/// What one read takes.
#[derive(Debug, Clone, Copy)]
pub(super) struct RawReadWork {
    pub(super) cpu_ms: f64,
    /// Of `cpu_ms`, what builds the columns of the new rows. They are kept for
    /// every reader, so a plan pays for them once per source
    /// (`NodeResourceUsageAndCost::columns_built`).
    pub(super) building_ms: f64,
    /// How long it takes when it comes first and builds them.
    pub(super) wall_ms: f64,
}

impl RawRead {
    /// Its work at `price`; `None` when that is no price of a repeated read.
    pub(super) fn work(&self, price: &UnitPrice) -> Option<RawReadWork> {
        let read = price.repeated_read?;
        let rows = self.rows as f64;
        let rows_in_slice = self
            .rows_per_ms
            .map_or(rows, |rows_per_ms| rows_per_ms * read.slice_ms as f64)
            .max(1.0);
        let new_rows = match self.rows_per_ms {
            Some(rows_per_ms) if self.per_second > 0.0 => {
                rows.min(rows_per_ms * 1_000.0 / self.per_second)
            }
            _ => rows,
        };
        let distinct_in = |rows: f64| match self.series {
            Some(series) => expected_distinct_values(rows, series.max(1) as f64),
            None => rows,
        };
        let new_series = match new_rows < rows_in_slice {
            true => distinct_in(new_rows),
            false => new_rows / rows_in_slice * distinct_in(rows_in_slice),
        };
        let on_one_thread = price.ns_per_unit * rows;
        let building = read.ns_per_new_unit * new_rows
            + read.ns_per_new_label * self.label_columns as f64 * new_series;
        let on_many = price.ns_per_invocation + building;
        Some(RawReadWork {
            cpu_ms: (on_one_thread + on_many) * 1e-6,
            building_ms: building * 1e-6,
            wall_ms: (on_one_thread + on_many / read.speedup) * 1e-6,
        })
    }
}

/// The distinct series expected in each slice of `rows` rows of `series` series,
/// added up over `slices` slices; `None` series: one per row.
fn series_per_slice(rows: f64, series: Option<f64>, slices: f64) -> f64 {
    match series {
        Some(series) => slices * expected_distinct_values(rows / slices, series.max(1.0)),
        None => rows,
    }
}

/// One scan of raw rows with predicates ([`FilteredRead`]).
pub(super) struct FilteredScan {
    pub(super) rows: f64,
    pub(super) rows_kept: f64,
    /// The rate its rows arrive at; `None` when unknown: one slice.
    pub(super) rows_per_ms: Option<f64>,
    /// The source's series, and those its predicates select.
    pub(super) series: Option<f64>,
    pub(super) series_kept: Option<f64>,
}

impl FilteredScan {
    pub(super) fn work(&self, price: &FilteredRead) -> RawReadWork {
        let rows_in_slice = self
            .rows_per_ms
            .map_or(self.rows, |rows_per_ms| rows_per_ms * price.slice_ms as f64);
        let slices = (self.rows / rows_in_slice.max(1.0)).max(1.0);
        let on_one_thread = price.ns_per_kept_unit_on_one_thread * self.rows_kept;
        let on_many = price.ns_per_series * series_per_slice(self.rows, self.series, slices)
            + price.ns_per_kept_series * series_per_slice(self.rows_kept, self.series_kept, slices)
            + price.ns_per_kept_unit * self.rows_kept;
        RawReadWork {
            cpu_ms: (on_one_thread + on_many) * 1e-6,
            building_ms: 0.0,
            wall_ms: (on_one_thread + on_many / price.speedup) * 1e-6,
        }
    }
}

/// The label columns of a source's rows: its text columns. Every one counts as
/// read: which of them a read needs depends on the operators above it.
pub(super) fn label_columns(schema: &Schema) -> usize {
    let text = |dtype: &FieldDataType| matches!(dtype, FieldDataType::Plain(DataType::Utf8));
    schema
        .fields
        .iter()
        .filter(|field| text(&field.dtype))
        .count()
}
