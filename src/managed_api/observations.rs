//! Controller diagnostics are observations of work, never mutations of its outcome.
use super::*;
use releases::telemetry::managed::{ControllerObservation, ObservationConflict};

pub(super) async fn record(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(input): Json<ControllerObservation>,
) -> Result<StatusCode, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    if !input.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let build = store
        .find_build(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    store
        .record_controller_observation(&build, &input)
        .map_err(|error| {
            if error.is::<ObservationConflict>() {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}
