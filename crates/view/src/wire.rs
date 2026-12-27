//! What an engine answers, as a host sends it to the service.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_engine::{
    BodyContent, BriefTraffic, ConsoleMessage, EngineError, NetworkRequest as Request, Refusal,
    RequestDetails, ResponseBody, ShownText, TabInfo, TrafficPoint,
};
use clast_browser_sdk::host::{
    DialogKind, HostBriefRequest, HostConsoleMessage, HostDialog, HostEvent, HostRequestDetails,
    HostRequestStep, HostResponseBody, HostResult, HostSender, HostSentBody, HostText,
    HostTrafficPoint, MarkerTarget,
};
use clast_browser_sdk::{ErrorBody, ErrorCode, Initiator, Level, NetworkRequest, SecretValue};

pub(crate) fn network_request(request: Request) -> NetworkRequest {
    NetworkRequest {
        id: request.id,
        method: request.method,
        url: request.url,
        resource_type: request.resource_type,
        status: request.status,
        mime_type: request.mime_type,
        failure: request.failure,
        script: None,
        messages: None,
    }
}

pub(crate) fn shown_text(text: &HostText) -> ShownText {
    match text.clone() {
        HostText::Address(text) => ShownText::Address(text),
        HostText::Title(text) => ShownText::Title(text),
        HostText::Error(text) => ShownText::Error(text),
        HostText::Page(text) => ShownText::Page(text),
    }
}

pub(crate) fn traffic_point(point: TrafficPoint) -> HostTrafficPoint {
    HostTrafficPoint {
        log: point.log,
        documents: point.documents,
        requests: point.requests,
        messages: point.messages,
    }
}

pub(crate) fn engine_traffic_point(point: HostTrafficPoint) -> TrafficPoint {
    TrafficPoint {
        log: point.log,
        documents: point.documents,
        requests: point.requests,
        messages: point.messages,
    }
}

pub(crate) fn request_details(details: RequestDetails) -> HostRequestDetails {
    HostRequestDetails {
        steps: details
            .steps
            .into_iter()
            .map(|step| HostRequestStep {
                method: step.method,
                url: step.url,
                request_headers: step.request_headers,
                response_headers: step.response_headers,
                status: step.status,
                body: step.body.map(|body| HostSentBody {
                    base64: body.bytes.map(|bytes| STANDARD.encode(bytes)),
                    size: body.size,
                    truncated: body.truncated,
                }),
            })
            .collect(),
        resource_type: details.resource_type,
        mime_type: details.mime_type,
        failure: details.failure,
        started_at_ms: details.started_at_ms,
        response_ms: details.response_ms,
        finished_ms: details.finished_ms,
        missed_events: details.missed_events,
    }
}

pub(crate) fn response_body(body: ResponseBody) -> HostResponseBody {
    let (text, base64) = match body.content {
        BodyContent::Text(text) => (Some(text), None),
        BodyContent::Binary(bytes) => (None, Some(STANDARD.encode(bytes))),
    };
    HostResponseBody {
        url: body.url,
        text,
        base64,
        truncated: body.truncated,
    }
}

/// `earlier` counts requests the tab made that `brief` does not know of.
pub(crate) fn brief_traffic(brief: BriefTraffic, earlier: u64) -> HostResult {
    HostResult::BriefTraffic {
        entries: brief
            .entries
            .into_iter()
            .map(|entry| HostBriefRequest {
                request: network_request(entry.request),
                number: entry.number,
                document_url: entry.document_url.map(SecretValue),
                main_frame: entry.main_frame,
            })
            .collect(),
        credential_headers: brief
            .credential_headers
            .into_iter()
            .map(|(id, headers)| {
                (
                    id,
                    headers
                        .into_iter()
                        .map(|(name, value)| (name, SecretValue(value)))
                        .collect(),
                )
            })
            .collect(),
        now: traffic_point(brief.now),
        dropped: brief.dropped + earlier,
        missed_events: brief.missed_events,
    }
}

pub(crate) fn engine_markers(markers: &[MarkerTarget]) -> Vec<clast_browser_engine::MarkerTarget> {
    let target = |marker: &MarkerTarget| clast_browser_engine::MarkerTarget {
        note: marker.note.clone(),
        r#ref: marker.r#ref.clone(),
        outline: marker.outline,
        reveal: marker.reveal,
    };
    markers.iter().map(target).collect()
}

pub(crate) fn console_message(message: ConsoleMessage) -> HostConsoleMessage {
    use clast_browser_engine::Level as Logged;
    HostConsoleMessage {
        level: match message.level {
            Logged::Debug => Level::Debug,
            Logged::Info => Level::Info,
            Logged::Warning => Level::Warning,
            Logged::Error => Level::Error,
        },
        text: message.text,
        url: message.url,
    }
}

pub(crate) fn error_body(error: EngineError) -> ErrorBody {
    // The service names the ref again; the detail names the input path.
    if let EngineError::PointRefused(_, refusal, detail) = error {
        let code = match refusal {
            Refusal::OutsideBox => ErrorCode::OutsideBox,
            Refusal::Covered => ErrorCode::Covered,
            Refusal::Transformed => ErrorCode::Transformed,
            Refusal::InFrame => ErrorCode::InFrame,
            Refusal::GeometryChanged => ErrorCode::GeometryChanged,
        };
        return ErrorBody {
            code,
            message: detail,
        };
    }
    let code = match error {
        EngineError::UnknownTab(_) => ErrorCode::UnknownTab,
        EngineError::UnknownRef(_) => ErrorCode::UnknownRef,
        EngineError::UnknownRequest(_) => ErrorCode::UnknownRequest,
        EngineError::UnknownCursor => ErrorCode::UnknownCursor,
        EngineError::StaleRef(_) | EngineError::StaleBeforeInput(_) => ErrorCode::StaleRef,
        EngineError::StaleRevision(_) => ErrorCode::StaleRevision,
        EngineError::NotInteractable(..) => ErrorCode::NotInteractable,
        EngineError::NavigationFailed(_) => ErrorCode::NavigationFailed,
        EngineError::HostUnavailable(_) => ErrorCode::HostUnavailable,
        EngineError::Unsupported(_) | EngineError::CannotCapture(_) => ErrorCode::Unsupported,
        EngineError::Busy(_) => ErrorCode::Busy,
        EngineError::Timeout(_) => ErrorCode::Timeout,
        EngineError::UnderHumanControl(_) => ErrorCode::UnderHumanControl,
        EngineError::PageCrashed => ErrorCode::PageCrashed,
        EngineError::ViewNotMounted(_) => ErrorCode::ViewNotMounted,
        EngineError::DialogOpen(_) | EngineError::DialogOpened(_) => ErrorCode::DialogOpen,
        EngineError::NoDialog(_) => ErrorCode::NoDialog,
        EngineError::Interrupted(_) => ErrorCode::Interrupted,
        EngineError::OutcomeUnknown(_) => ErrorCode::OutcomeUnknown,
        EngineError::InvalidSelector(_) | EngineError::InvalidAnchor => ErrorCode::BadRequest,
        _ => ErrorCode::Engine,
    };
    let message = match error {
        // The service adds the prefix again.
        EngineError::Engine(message) => message,
        error => error.to_string(),
    };
    ErrorBody { code, message }
}

/// The engine's dialog as the host reports it, with the URL of the frame
/// that opened it: the service marks its text with that origin, not the tab's.
pub(crate) fn host_dialog(dialog: clast_browser_engine::Dialog) -> HostDialog {
    HostDialog {
        url: Some(dialog.url),
        kind: match dialog.kind {
            clast_browser_engine::DialogKind::Alert => DialogKind::Alert,
            clast_browser_engine::DialogKind::Confirm => DialogKind::Confirm,
            clast_browser_engine::DialogKind::Prompt => DialogKind::Prompt,
            clast_browser_engine::DialogKind::BeforeUnload => DialogKind::BeforeUnload,
        },
        message: dialog.message,
        default_prompt: dialog.default_prompt,
    }
}

/// Tells the service what changed in `tab` since `previous`.
pub(crate) async fn publish(
    sender: &HostSender,
    tab: &str,
    info: &TabInfo,
    previous: Option<&TabInfo>,
    initiator: Option<Initiator>,
) -> clast_browser_sdk::Result<()> {
    if previous.is_none_or(|p| p.revision != info.revision) {
        sender
            .event(
                tab,
                HostEvent::Committed {
                    url: info.url.clone(),
                    revision_hint: info.revision,
                    can_go_back: info.can_go_back,
                    can_go_forward: info.can_go_forward,
                    initiator,
                },
            )
            .await?;
    } else if previous.is_some_and(|p| {
        p.url != info.url
            || p.can_go_back != info.can_go_back
            || p.can_go_forward != info.can_go_forward
    }) {
        sender
            .event(
                tab,
                HostEvent::UrlChanged {
                    url: info.url.clone(),
                    can_go_back: Some(info.can_go_back),
                    can_go_forward: Some(info.can_go_forward),
                },
            )
            .await?;
    }
    if previous.is_none_or(|p| p.title != info.title) {
        sender
            .event(
                tab,
                HostEvent::Title {
                    url: info.url.clone(),
                    title: info.title.clone(),
                },
            )
            .await?;
    }
    Ok(())
}
