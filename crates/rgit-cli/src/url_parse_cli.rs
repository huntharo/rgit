//! Native `rgit url-parse` CLI handler.

use std::{ffi::OsString, io::Write};

use clap::Args;
use rgit_core::url_parse::{UrlComponent, parse_git_url};

use crate::{Result, os_bytes};

#[derive(Args)]
#[command(
    args_override_self = true,
    about = "Validate and extract components from Git URLs."
)]
pub(crate) struct UrlParseArgs {
    /// Which URL component to extract (scheme, user, password, host, port, path).
    #[arg(
        short = 'c',
        long = "component",
        value_name = "component",
        overrides_with = "no_component"
    )]
    component: Option<String>,
    #[arg(long = "no-component", overrides_with = "component")]
    no_component: bool,
    /// One or more URLs to validate or extract from.
    #[arg(required = true, value_name = "url")]
    urls: Vec<OsString>,
}

pub(crate) fn run(args: &UrlParseArgs, out: &mut impl Write) -> Result<u8> {
    let component = if args.no_component {
        None
    } else if let Some(name) = &args.component {
        match UrlComponent::parse(name) {
            Ok(component) => Some(component),
            Err(error) => {
                diagnostic!("fatal: {error}");
                return Ok(128);
            }
        }
    } else {
        None
    };
    for raw in &args.urls {
        let bytes = os_bytes(raw)?;
        match parse_git_url(bytes.as_ref()) {
            Ok(parsed) => {
                if let Some(component) = component {
                    out.write_all(parsed.component(component))?;
                    writeln!(out)?;
                }
            }
            Err(error) => {
                diagnostic!("fatal: {error}");
                return Ok(128);
            }
        }
    }
    Ok(0)
}
