use std::io::Write;

use chrono::{DateTime, Utc};

use super::Report;
use crate::errors::Result;

/// Presentation formats for work reports.
#[derive(Debug, Clone, Copy)]
pub enum Format {
    Text,
    Markdown,
    Json,
}

impl Report {
    /// Writes groups directly to the destination without constructing another complete report string.
    pub fn write_to(&self, writer: &mut impl Write, format: Format) -> Result<()> {
        if matches!(format, Format::Json) {
            serde_json::to_writer_pretty(&mut *writer, self)?;
            writeln!(writer)?;
            return Ok(());
        }
        let markdown = matches!(format, Format::Markdown);
        writeln!(writer, "{}Work summary\n", if markdown { "# " } else { "" })?;
        let prefix = if markdown { "- " } else { "" };
        writeln!(
            writer,
            "{prefix}Range: {} to {} (end exclusive)",
            stamp(self.range.since, "beginning"),
            stamp(self.range.until_exclusive, "unbounded")
        )?;
        writeln!(writer, "{prefix}Grouped: by {}", self.group_by.as_str())?;
        writeln!(writer, "{prefix}Attributed by: {}", self.by.as_str())?;
        writeln!(writer, "{prefix}Time zone: {}", self.timezone)?;
        writeln!(
            writer,
            "{prefix}Indexed: {} ({})",
            self.indexed_at.to_rfc3339(),
            if self.cached { "cached" } else { "refreshed" }
        )?;
        let counts = &self.totals.counts;
        writeln!(
            writer,
            "{prefix}Totals: {} sessions, {} messages, {} projects, {} providers, {} days represented",
            counts.session_count,
            counts.message_count,
            counts.project_count,
            counts.provider_count,
            counts.attributed_days
        )?;
        if let Some(seconds) = self.totals.session_span_seconds {
            writeln!(
                writer,
                "{prefix}Session span: {} to {} ({seconds} seconds; not time worked)",
                stamp(self.totals.first_activity, "unknown"),
                stamp(self.totals.last_activity, "unknown")
            )?;
        }
        writeln!(writer)?;
        if self.buckets.is_empty() {
            writeln!(writer, "No sessions match this range and filters.\n")?;
        }
        for bucket in &self.buckets {
            let label = clean(&bucket.label, markdown);
            if markdown {
                writeln!(
                    writer,
                    "## {label}\n\n- Sessions: {}\n- Messages: {}\n",
                    bucket.counts.session_count, bucket.counts.message_count
                )?;
            } else {
                writeln!(
                    writer,
                    "{label}  ({} sessions, {} messages)",
                    bucket.counts.session_count, bucket.counts.message_count
                )?;
            }
        }
        writeln!(
            writer,
            "\nMessage totals cover whole selected sessions. Days represented count their attributed dates, not every day worked."
        )?;
        for warning in &self.warnings {
            writeln!(writer, "\nWarning: {}", clean(warning, markdown))?;
        }
        Ok(())
    }
}

fn stamp(date: Option<DateTime<Utc>>, absent: &str) -> String {
    date.map(|date| date.to_rfc3339())
        .unwrap_or_else(|| absent.to_string())
}

pub(crate) fn clean(value: &str, markdown: bool) -> String {
    let mut output = String::new();
    for character in value.chars() {
        if character.is_control() {
            output.push(' ');
        } else {
            if markdown && "\\`*_{}[]<>()#+!|".contains(character) {
                output.push('\\');
            }
            output.push(character);
        }
    }
    output
}
