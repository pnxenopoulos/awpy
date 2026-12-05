//! Owned column accumulation for snapshot callbacks.
use awpy::PlayerState;
use polars::prelude::*;

trait IntoSnapshotColumn {
    fn into_snapshot_column(self, name: PlSmallStr) -> Column;
}

macro_rules! column_conversions {
    ($constructor:path; $($ty:ty),+ $(,)?) => {
        $(impl IntoSnapshotColumn for Vec<$ty> {
            fn into_snapshot_column(self, name: PlSmallStr) -> Column {
                $constructor(name, self).into_column()
            }
        })+
    };
}

// Plain numeric columns can use their existing buffers.
column_conversions!(Series::from_vec; i32, f32);
column_conversions!(Series::new;
    bool, String, Option<u64>, Option<String>, Option<&'static str>, Option<f32>, Option<bool>,
);

// Keep storage and output order in one schema declaration.
macro_rules! snapshot_columns {
    ($($(#[$attr:meta])* $field:ident: $ty:ty,)+) => {
        #[derive(Default)]
        pub struct SnapshotColumns { $($field: Vec<$ty>),+ }

        impl SnapshotColumns {
            pub fn with_capacity(capacity: usize) -> Self {
                Self { $($field: Vec::with_capacity(capacity)),+ }
            }

            pub fn push(&mut self, state: PlayerState) {
                $(self.$field.push(state.$field);)+
            }

            pub fn into_frame(self) -> PolarsResult<DataFrame> {
                DataFrame::new(self.tick.len(), vec![
                    $(self.$field.into_snapshot_column(stringify!($field).into())),+
                ])
            }
        }
    };
}

awpy::with_player_state_fields!(snapshot_columns);

impl Extend<PlayerState> for SnapshotColumns {
    fn extend<T: IntoIterator<Item = PlayerState>>(&mut self, rows: T) {
        for row in rows {
            self.push(row);
        }
    }
}

impl FromIterator<PlayerState> for SnapshotColumns {
    fn from_iter<T: IntoIterator<Item = PlayerState>>(rows: T) -> Self {
        let rows = rows.into_iter();
        let mut columns = Self::with_capacity(rows.size_hint().0);
        columns.extend(rows);
        columns
    }
}
