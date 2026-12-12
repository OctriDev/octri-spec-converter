//! Offline parser transport for hosts that cannot load the native bindings.
//! Process isolation and deadlines belong to the service's existing supervisor.
use octri_parser::{Address, Limits, NoIo, ParserError, Report, Request};
use serde::Deserialize;
use std::io::{Read, Write};

const MAX_BYTES: usize = octri_converter::MAX_ENVELOPE_BYTES;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Envelope {
    abi_version: u32,
    request: Request,
    /// Validate into the shared-node graph instead of a copied-out document.
    #[serde(default)]
    graph: bool,
    /// The root source follows the envelope's line, unescaped, instead of
    /// travelling in `input.content`.
    #[serde(default)]
    content_follows: bool,
}

fn failure(code: &str, message: &str) -> ParserError {
    ParserError::new(code, message, Address::default())
}

fn decode(text: &str) -> octri_parser::Result<Envelope> {
    octri_parser::wire::decode_json("", text)
        .map_err(|error| failure("INVALID_REQUEST", &error.message))
}

/// Reads `<envelope>\n<source text>`. Any other input is left to `decode`,
/// as is input over the transport limit, which was cut short while reading.
fn decode_framed(raw: &str) -> Option<Envelope> {
    if raw.len() > MAX_BYTES {
        return None;
    }
    let (line, source) = raw.split_once('\n')?;
    let mut envelope = decode(line).ok()?;
    if !envelope.content_follows || envelope.request.input.content.is_some() {
        return None;
    }
    envelope.request.input.content = Some(source.to_owned());
    Some(envelope)
}

fn check_limits(limits: &Limits) -> octri_parser::Result<()> {
    let maximum = Limits::default();
    let bounded = [
        (limits.max_document_bytes, maximum.max_document_bytes),
        (limits.max_total_bytes, maximum.max_total_bytes),
        (limits.max_documents, maximum.max_documents),
        (limits.max_nodes, maximum.max_nodes),
        (limits.max_depth, maximum.max_depth),
        (limits.max_output_bytes, maximum.max_output_bytes),
        (limits.max_diagnostics, maximum.max_diagnostics),
    ];
    if bounded
        .iter()
        .any(|(value, ceiling)| *value == 0 || value > ceiling)
        || limits.max_aliases > maximum.max_aliases
    {
        return Err(failure(
            "INVALID_OPTIONS",
            "Parser limits may lower but never exceed the service ceilings",
        ));
    }
    Ok(())
}

fn execute() -> octri_parser::Result<Report> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments
        .next()
        .is_some_and(|argument| argument != "execute")
        || arguments.next().is_some()
    {
        return Err(failure(
            "INVALID_REQUEST",
            "Use execute with a parser ABI version 1 envelope on stdin",
        ));
    }
    let mut raw = String::new();
    std::io::stdin()
        .take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut raw)
        .map_err(|_| failure("INVALID_REQUEST", "Request must contain valid UTF-8 JSON"))?;
    let envelope = match decode_framed(&raw) {
        Some(envelope) => envelope,
        None => decode(&raw)?,
    };
    drop(raw);
    if envelope.abi_version != 1 {
        return Err(failure("ABI_VERSION", "Expected parser ABI version 1"));
    }
    if envelope.content_follows && envelope.request.input.content.is_none() {
        return Err(failure(
            "INVALID_REQUEST",
            "contentFollows requires the source text after the envelope's line",
        ));
    }
    check_limits(&envelope.request.options.limits)?;
    let resolve = &envelope.request.options.resolve;
    if resolve.http || resolve.allow_private || resolve.file_root.is_some() {
        return Err(failure(
            "HOST_CAPABILITY_DENIED",
            "Parser service accepts supplied source bytes only; file and network capabilities are unavailable",
        ));
    }
    // Hosts read source text, not per-node source locations or a second parsed
    // copy of each source. Those were most of a large specification's report.
    if envelope.graph {
        let mut report = octri_parser::execute_graph(envelope.request, &mut NoIo)?;
        // A graph host reads the dereferenced description; validation has
        // already used the inspection, which was 40% of a large reply.
        report.inspection = None;
        return Ok(report);
    }
    let mut report = octri_parser::execute(envelope.request, &mut NoIo)?;
    for source in &mut report.sources {
        source.document = serde_json::Value::Null;
        source.locations.clear();
    }
    // `document` already serializes the graph.
    report.graph = None;
    Ok(report)
}

fn main() {
    let result = execute();
    let mut failed = result.is_err();
    let mut output = octri_parser::wire::encode_report(result);
    if output.len() > MAX_BYTES {
        output = octri_parser::wire::encode_report(Err(failure(
            "OUTPUT_LIMIT",
            "Parser response exceeds 128 MiB",
        )));
        failed = true;
    }
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .is_err()
    {
        std::process::exit(2);
    }
    std::process::exit(if failed { 2 } else { 0 });
}
