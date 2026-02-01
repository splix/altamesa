use crate::columns::Columns;
use crate::data_source::DataSource;

/// Trait for controlling how data is displayed in a table view.
/// Handles column sizing and layout, separate from data access.
pub trait DataView {
    /// Returns the columns configuration for this view.
    fn columns(&self) -> &Columns;

    /// Returns mutable access to the columns configuration.
    fn columns_mut(&mut self) -> &mut Columns;
}

/// Combined trait for types that provide both data access and view configuration.
/// Used for storing trait objects that need both capabilities.
pub trait TableData: DataSource + DataView {}

impl<T: DataSource + DataView> TableData for T {}
