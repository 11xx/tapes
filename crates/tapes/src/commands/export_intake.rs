//! Handlers for `export`, `intake`, and `exchange`.

use std::path::PathBuf;

use agent_tapes_core::byte_size::{ByteBound, ByteSize};
use anyhow::{anyhow, Result};

use crate::cli::{InputFormatArg, ReadArgs, SessionQueryArgs, TurnKindArgs};
use crate::remote_cli::{remote_export, remote_export_args};
use crate::render::exchange::render_exchange_human;
use crate::render::{
    eprint_unplaced_note, print_manifest, print_selection_manifest, print_selection_warnings,
};
use crate::{misuse, t3_reference};

#[allow(clippy::too_many_arguments)]
pub(crate) fn exchange(
    thread: String,
    prompts: usize,
    from: Option<String>,
    to: Option<String>,
    turn_chars: usize,
    max_bytes: ByteSize,
    delegates: bool,
    delegate_status: Option<String>,
    max_delegates: usize,
    json: bool,
) -> Result<()> {
    let options = agent_tapes_core::t3_exchange::ExchangeOptions {
        prompts,
        from,
        to,
        turn_chars,
        max_bytes: usize::try_from(max_bytes.get())
            .map_err(|_| misuse("--max-bytes exceeds platform limit"))?,
        delegates,
        delegate_status,
        max_delegates: Some(max_delegates),
    };
    options.validate().map_err(|e| misuse(format!("{e:#}")))?;
    let (store, thread_id) = t3_reference::resolve_exchange_target(&thread)?;
    let view = agent_tapes_core::t3_exchange::read(&store, &thread_id, &options)?;
    if json {
        println!("{}", serde_json::to_string(&view)?);
    } else {
        print!("{}", render_exchange_human(&view, options.max_bytes));
    }
    Ok(())
}

pub(crate) fn export(
    query: SessionQueryArgs,
    read: ReadArgs,
    bundle: Option<PathBuf>,
    kinds: TurnKindArgs,
    full: bool,
    evidence: bool,
    remote: Option<String>,
) -> Result<()> {
    query.validate_input()?;
    read.refuse_supplied(&query.input)?;
    if evidence && !query.input.supplied() {
        return Err(anyhow!(
            "--evidence copies the bytes of a supplied input; an installed recording's \
             file is already the evidence"
        ));
    }
    if evidence && matches!(query.input.input_format, InputFormatArg::Cos) {
        return Err(anyhow!(
            "--evidence is unavailable for COS: the observation spans multiple local message files"
        ));
    }
    if full && query.input.supplied() {
        return Err(anyhow!(
            "--full reads installed recordings; a supplied input is bounded by \
             --scan-bytes, --decoded-bytes, and --record-bytes"
        ));
    }
    if remote.is_some() && query.input.native() {
        return Err(anyhow!("--native-store conflicts with --remote"));
    }
    if let Some(destination) = remote.as_deref() {
        let args = remote_export_args(&query, &read, &kinds, full, bundle.as_deref());
        let manifest = remote_export(destination, &args)?;
        print!("{manifest}");
        return Ok(());
    }
    let view = kinds.selection().map(|(kept, _)| kept);
    let whole = if full {
        agent_tapes_core::ExportRead::Whole
    } else if evidence {
        agent_tapes_core::ExportRead::Evidence
    } else {
        agent_tapes_core::ExportRead::Bounded
    };
    let installed_backends = (!query.input.supplied())
        .then(|| {
            if full {
                query.input.backends()
            } else {
                read.backends(&query.input)
            }
        })
        .transpose()?;
    let latest_warnings = installed_backends.as_deref().map_or_else(
        || Ok(Vec::new()),
        |backends| query.latest_warnings(backends),
    )?;
    print_selection_warnings(&latest_warnings);
    if let Some(one) = query.single() {
        let bundle = if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::export_with_backends(&backends, one, bundle.as_deref(), view, whole)?
        } else {
            agent_tapes_core::export_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                one,
                bundle.as_deref(),
                view,
                whole,
            )?
        };
        print_manifest(&bundle);
    } else {
        query.validate_window()?;
        query.describe_search();
        let export = if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::export_selection_with_backends(
                &backends,
                &query.set(),
                bundle.as_deref(),
                view,
                whole,
            )?
        } else {
            agent_tapes_core::export_selection_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                &query.set(),
                bundle.as_deref(),
                view,
                whole,
            )?
        };
        print_selection_manifest(&export);
        eprint_unplaced_note(export.manifest.unplaced.as_ref(), export.manifest.scanned);
        if export.every_session_failed() {
            return Err(anyhow!(
                "no selected session could be exported; {} names each failure",
                export.manifest_file.path.display()
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn intake(
    describe: bool,
    input: Vec<PathBuf>,
    input_format: InputFormatArg,
    contract: String,
    source_scope: Option<String>,
    max_record_bytes: ByteBound,
    scan_bytes: ByteBound,
    decoded_bytes: ByteBound,
) -> Result<()> {
    if describe {
        println!(
            "{}",
            serde_json::to_string_pretty(&agent_tapes_core::intake::wire::describe())?
        );
        return Ok(());
    }
    if contract != agent_tapes_core::intake::wire::INTAKE_CONTRACT_V1 {
        return Err(misuse(format!(
            "unsupported intake contract `{contract}`; supported contracts: {}",
            agent_tapes_core::intake::wire::INTAKE_CONTRACT_V1
        )));
    }
    if input.is_empty() {
        return Err(misuse(
            "pass `--describe` or at least one `--input PATH` to `tapes intake`",
        ));
    }
    let mut options = agent_tapes_core::intake::IntakeOptions::new(input, input_format.into());
    options.contract = contract;
    options.source_scope = source_scope;
    options.max_record_bytes = max_record_bytes.as_option();
    options.scan_bytes = scan_bytes.as_option();
    options.decoded_bytes = decoded_bytes.as_option();
    if let Err(err) = options.validate() {
        return Err(misuse(format!("{err:#}")));
    }
    let stdout = std::io::stdout();
    agent_tapes_core::intake::run(&options, stdout.lock())?;
    Ok(())
}
