use nanobook::Event;
use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;

#[pyclass(name = "Event", module = "nanobook", from_py_object)]
#[derive(Clone)]
pub struct PyEvent {
    pub inner: Event,
}

#[pymethods]
impl PyEvent {
    #[new]
    fn new(state: &str) -> PyResult<Self> {
        let inner = serde_json::from_str(state)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok(Self { inner })
    }

    fn __getnewargs__(&self) -> PyResult<(String,)> {
        let state = serde_json::to_string(&self.inner)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok((state,))
    }

    #[getter]
    fn kind(&self) -> String {
        match &self.inner {
            Event::SubmitLimit { .. } => "submit_limit".to_string(),
            Event::SubmitLimitWithOwner { .. } => "submit_limit_with_owner".to_string(),
            Event::SetStpPolicy { .. } => "set_stp_policy".to_string(),
            Event::SubmitMarket { .. } => "submit_market".to_string(),
            Event::Cancel { .. } => "cancel".to_string(),
            Event::Modify { .. } => "modify".to_string(),
            Event::SubmitStopMarket { .. } => "submit_stop_market".to_string(),
            Event::SubmitStopLimit { .. } => "submit_stop_limit".to_string(),
            Event::SubmitTrailingStopMarket { .. } => "submit_trailing_stop_market".to_string(),
            Event::SubmitTrailingStopLimit { .. } => "submit_trailing_stop_limit".to_string(),
        }
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self.inner)
    }

    pub fn __getstate__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let json = serde_json::to_string(&self.inner)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        json.into_py_any(py)
    }

    pub fn __setstate__(&mut self, state: Bound<'_, PyAny>) -> PyResult<()> {
        let json: String = state.extract()?;
        self.inner = serde_json::from_str(&json)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        Ok(())
    }
}
