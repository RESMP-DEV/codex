use std::path::PathBuf;

use crate::parser::ADD_FILE_MARKER;
use crate::parser::BEGIN_PATCH_MARKER;
use crate::parser::CHANGE_CONTEXT_MARKER;
use crate::parser::DELETE_FILE_MARKER;
use crate::parser::EMPTY_CHANGE_CONTEXT_MARKER;
use crate::parser::END_PATCH_MARKER;
use crate::parser::EOF_MARKER;
use crate::parser::Hunk;
use crate::parser::MOVE_TO_MARKER;
use crate::parser::ParseError;
use crate::parser::UPDATE_FILE_MARKER;
use crate::parser::UpdateFileChunk;

use Hunk::*;
use ParseError::*;

const ENVIRONMENT_ID_MARKER: &str = "*** Environment ID:";

/// Parses a unified-diff hunk header of the form
/// `@@ -<start>[,<count>] +<start>[,<count>] @@[ <context>]`.
///
/// Returns `None` when `line` is not a unified-diff hunk header, otherwise
/// `Some(None)` for a header without trailing context and `Some(Some(text))`
/// for a header whose trailing text should be used as the change context.
///
/// This intentionally avoids a regular-expression dependency: the grammar is
/// simple enough to parse by hand.
fn parse_unified_diff_hunk_header(line: &str) -> Option<Option<&str>> {
    let rest = line.strip_prefix("@@ ")?;
    let rest = rest.strip_prefix('-')?;
    let rest = consume_diff_range(rest)?;
    let rest = rest.strip_prefix(' ')?;
    let rest = rest.strip_prefix('+')?;
    let rest = consume_diff_range(rest)?;
    let rest = rest.strip_prefix(' ')?;
    let rest = rest.strip_prefix("@@")?;
    if rest.is_empty() {
        return Some(None);
    }
    // The trailing context, if any, must be separated from the closing `@@` by
    // a single space.
    let trailing = rest.strip_prefix(' ')?;
    if trailing.is_empty() {
        return None;
    }
    Some(Some(trailing))
}

/// Consumes a `<digits>` or `<digits>,<digits>` diff range and returns the
/// remaining text.
fn consume_diff_range(text: &str) -> Option<&str> {
    let digits_end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if digits_end == 0 {
        return None;
    }
    let rest = &text[digits_end..];
    let Some(rest) = rest.strip_prefix(',') else {
        return Some(rest);
    };
    let count_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if count_end == 0 {
        return None;
    }
    Some(&rest[count_end..])
}

#[derive(Debug, Default, Clone)]
pub struct StreamingPatchParser {
    line_buffer: String,
    state: StreamingParserState,
    line_number: usize,
}

#[derive(Debug, Default, Clone)]
struct StreamingParserState {
    mode: StreamingParserMode,
    hunks: Vec<Hunk>,
    environment_id: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
enum StreamingParserMode {
    #[default]
    NotStarted,
    StartedPatch,
    AddFile,
    DeleteFile,
    UpdateFile {
        /// Line number of the `*** Update File:` header that opened the current block.
        hunk_line_number: usize,
        /// Index into [`StreamingParserState::hunks`] of the `UpdateFile` hunk that
        /// receives the chunks of the current block.
        target_index: usize,
        /// Number of chunks contributed by the current `*** Update File:` block.
        block_chunks: usize,
        /// Whether the current block may still declare a `*** Move to:` directive.
        awaiting_move: bool,
        /// Whether the current block was coalesced into a previously seen hunk.
        coalesced: bool,
    },
    EndedPatch,
}

impl StreamingPatchParser {
    pub fn environment_id(&self) -> Option<&str> {
        self.state.environment_id.as_deref()
    }

    fn ensure_update_hunk_is_not_empty(&self, line: &str) -> Result<(), ParseError> {
        let StreamingParserMode::UpdateFile {
            hunk_line_number,
            target_index,
            block_chunks,
            ..
        } = self.state.mode
        else {
            return Ok(());
        };
        let Some(Hunk::UpdateFile { path, chunks, .. }) = self.state.hunks.get(target_index) else {
            return Ok(());
        };
        if block_chunks == 0 {
            return Err(InvalidHunkError {
                message: format!("Update file hunk for path '{}' is empty", path.display()),
                line_number: hunk_line_number,
            });
        }
        if chunks
            .last()
            .is_some_and(|chunk| chunk.old_lines.is_empty() && chunk.new_lines.is_empty())
        {
            if line == END_PATCH_MARKER {
                return Err(InvalidHunkError {
                    message: "Update hunk does not contain any lines".to_string(),
                    line_number: self.line_number,
                });
            }
            return Err(InvalidHunkError {
                message: format!(
                    "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                ),
                line_number: self.line_number,
            });
        }
        Ok(())
    }

    /// Returns the index of an existing `UpdateFile` hunk that a repeated
    /// `*** Update File: <path>` block can be coalesced into.
    ///
    /// Coalescing is only allowed when the path is exclusively owned by update
    /// hunks that do not move the file, so that conflicting operations are
    /// still reported as `multiple operations target <path>` by
    /// `verify_apply_patch_args`.
    fn coalesce_target_index(&self, path: &std::path::Path) -> Option<usize> {
        let mut target: Option<usize> = None;
        for (index, hunk) in self.state.hunks.iter().enumerate() {
            match hunk {
                Hunk::UpdateFile {
                    path: hunk_path,
                    move_path,
                    ..
                } if hunk_path == path => {
                    if move_path.is_some() {
                        return None;
                    }
                    target = Some(index);
                }
                Hunk::AddFile {
                    path: hunk_path, ..
                }
                | Hunk::DeleteFile { path: hunk_path }
                    if hunk_path == path =>
                {
                    return None;
                }
                _ => {}
            }
        }
        target
    }

    fn handle_hunk_headers_and_end_patch(&mut self, trimmed: &str) -> Result<bool, ParseError> {
        if matches!(self.state.mode, StreamingParserMode::StartedPatch)
            && let Some(environment_id) = trimmed.strip_prefix(ENVIRONMENT_ID_MARKER)
        {
            if self.state.environment_id.is_some() {
                return Err(InvalidPatchError(
                    "apply_patch environment_id cannot be specified more than once".to_string(),
                ));
            }
            let environment_id = environment_id.trim();
            if environment_id.is_empty() {
                return Err(InvalidPatchError(
                    "apply_patch environment_id cannot be empty".to_string(),
                ));
            }
            self.state.environment_id = Some(environment_id.to_string());
            return Ok(true);
        }
        if trimmed == END_PATCH_MARKER {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.mode = StreamingParserMode::EndedPatch;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(ADD_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.hunks.push(AddFile {
                path: PathBuf::from(path),
                contents: String::new(),
            });
            self.state.mode = StreamingParserMode::AddFile;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(DELETE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.hunks.push(DeleteFile {
                path: PathBuf::from(path),
            });
            self.state.mode = StreamingParserMode::DeleteFile;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(UPDATE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            let path = PathBuf::from(path);
            // Repeated `*** Update File:` blocks for the same path are coalesced
            // into the existing hunk so that the chunks end up in a single
            // operation instead of being rejected as conflicting operations.
            let (target_index, coalesced) = match self.coalesce_target_index(&path) {
                Some(index) => (index, true),
                None => {
                    let index = self.state.hunks.len();
                    self.state.hunks.push(UpdateFile {
                        path,
                        move_path: None,
                        chunks: Vec::new(),
                    });
                    (index, false)
                }
            };
            self.state.mode = StreamingParserMode::UpdateFile {
                hunk_line_number: self.line_number,
                target_index,
                block_chunks: 0,
                awaiting_move: true,
                coalesced,
            };
            return Ok(true);
        }
        Ok(false)
    }

    pub fn push_delta(&mut self, delta: &str) -> Result<Vec<Hunk>, ParseError> {
        for ch in delta.chars() {
            if ch == '\n' {
                let mut line = std::mem::take(&mut self.line_buffer);
                line.truncate(line.strip_suffix('\r').map_or(line.len(), str::len));
                self.line_number += 1;
                self.process_line(&line)?;
            } else {
                self.line_buffer.push(ch);
            }
        }

        Ok(self.state.hunks.clone())
    }

    pub fn finish(&mut self) -> Result<Vec<Hunk>, ParseError> {
        if !self.line_buffer.is_empty() {
            let line = std::mem::take(&mut self.line_buffer);
            self.line_number += 1;
            if line.trim() == END_PATCH_MARKER {
                self.ensure_update_hunk_is_not_empty(line.trim())?;
                self.state.mode = StreamingParserMode::EndedPatch;
            } else {
                self.process_line(&line)?;
            }
        }

        if !matches!(self.state.mode, StreamingParserMode::EndedPatch) {
            return Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ));
        }

        Ok(self.state.hunks.clone())
    }

    fn process_line(&mut self, line: &str) -> Result<(), ParseError> {
        let trimmed = line.trim();
        match self.state.mode {
            StreamingParserMode::NotStarted => {
                if trimmed == BEGIN_PATCH_MARKER {
                    self.state.mode = StreamingParserMode::StartedPatch;
                    return Ok(());
                }
                Err(InvalidPatchError(
                    "The first line of the patch must be '*** Begin Patch'".to_string(),
                ))
            }
            StreamingParserMode::StartedPatch => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{trimmed}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::AddFile => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                if let Some(line_to_add) = line.strip_prefix('+')
                    && let Some(AddFile { contents, .. }) = self.state.hunks.last_mut()
                {
                    contents.push_str(line_to_add);
                    contents.push('\n');
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{trimmed}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::DeleteFile => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{trimmed}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::UpdateFile {
                hunk_line_number,
                target_index,
                block_chunks,
                awaiting_move,
                coalesced,
            } => {
                let update_line = line.trim_end();
                if self.handle_hunk_headers_and_end_patch(update_line)? {
                    return Ok(());
                }

                let mut block_chunks = block_chunks;
                let mut awaiting_move = awaiting_move;

                let last_chunk_is_end_of_file = match self.state.hunks.get(target_index) {
                    Some(Hunk::UpdateFile { chunks, .. }) => {
                        chunks.last().is_some_and(|chunk| chunk.is_end_of_file)
                    }
                    _ => false,
                };
                if block_chunks > 0 && last_chunk_is_end_of_file {
                    if update_line.is_empty() {
                        return Ok(());
                    }
                    if update_line != EMPTY_CHANGE_CONTEXT_MARKER
                        && !update_line.starts_with(CHANGE_CONTEXT_MARKER)
                    {
                        return Err(InvalidHunkError {
                            message: format!(
                                "Expected update hunk to start with a @@ context marker, got: '{line}'"
                            ),
                            line_number: self.line_number,
                        });
                    }
                }

                if awaiting_move
                    && let Some(move_to_path) = update_line.strip_prefix(MOVE_TO_MARKER)
                {
                    let new_move_path = PathBuf::from(move_to_path);
                    if coalesced {
                        // The current block was coalesced into an existing hunk, so the
                        // move cannot be attached to it without dropping the earlier
                        // chunks. Push a dedicated hunk instead so that verification
                        // still reports `multiple operations target <path>`.
                        let path = match &self.state.hunks[target_index] {
                            Hunk::UpdateFile { path, .. } => path.clone(),
                            _ => PathBuf::new(),
                        };
                        let new_index = self.state.hunks.len();
                        self.state.hunks.push(UpdateFile {
                            path,
                            move_path: Some(new_move_path),
                            chunks: Vec::new(),
                        });
                        self.state.mode = StreamingParserMode::UpdateFile {
                            hunk_line_number,
                            target_index: new_index,
                            block_chunks: 0,
                            awaiting_move: false,
                            coalesced: false,
                        };
                    } else {
                        if let Hunk::UpdateFile { move_path, .. } =
                            &mut self.state.hunks[target_index]
                        {
                            *move_path = Some(new_move_path);
                        }
                        self.state.mode = StreamingParserMode::UpdateFile {
                            hunk_line_number,
                            target_index,
                            block_chunks,
                            awaiting_move: false,
                            coalesced: false,
                        };
                    }
                    return Ok(());
                }

                let Some(Hunk::UpdateFile { chunks, .. }) = self.state.hunks.get_mut(target_index)
                else {
                    return Err(InvalidPatchError(
                        "Internal apply_patch parser state error".to_string(),
                    ));
                };

                if (update_line == EMPTY_CHANGE_CONTEXT_MARKER
                    || update_line.starts_with(CHANGE_CONTEXT_MARKER))
                    && chunks.last().is_some_and(|chunk| {
                        chunk.old_lines.is_empty() && chunk.new_lines.is_empty()
                    })
                {
                    return Err(InvalidHunkError {
                        message: format!(
                            "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                        ),
                        line_number: self.line_number,
                    });
                }

                if update_line == EMPTY_CHANGE_CONTEXT_MARKER {
                    chunks.push(UpdateFileChunk::default());
                    block_chunks += 1;
                    awaiting_move = false;
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                // Unified-diff hunk headers (`@@ -1,2 +3,4 @@`) are normalized so the
                // numeric range is not mistaken for a change context. Only the optional
                // trailing text after the closing `@@` is kept as the change context.
                if let Some(trailing_context) = parse_unified_diff_hunk_header(update_line) {
                    chunks.push(UpdateFileChunk {
                        change_context: trailing_context.map(str::to_string),
                        ..UpdateFileChunk::default()
                    });
                    block_chunks += 1;
                    awaiting_move = false;
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if let Some(change_context) = update_line.strip_prefix(CHANGE_CONTEXT_MARKER) {
                    chunks.push(UpdateFileChunk {
                        change_context: Some(change_context.to_string()),
                        ..UpdateFileChunk::default()
                    });
                    block_chunks += 1;
                    awaiting_move = false;
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if update_line == EOF_MARKER {
                    if block_chunks > 0
                        && chunks.last().is_some_and(|chunk| {
                            chunk.old_lines.is_empty() && chunk.new_lines.is_empty()
                        })
                    {
                        return Err(InvalidHunkError {
                            message: "Update hunk does not contain any lines".to_string(),
                            line_number: self.line_number,
                        });
                    }
                    if block_chunks > 0
                        && let Some(chunk) = chunks.last_mut()
                    {
                        chunk.is_end_of_file = true;
                    }
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if line.is_empty() {
                    if block_chunks == 0 {
                        chunks.push(UpdateFileChunk::default());
                        block_chunks += 1;
                    }
                    awaiting_move = false;
                    if let Some(chunk) = chunks.last_mut() {
                        chunk.push_context_line(String::new());
                    }
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if let Some(line_to_add) = line.strip_prefix(' ') {
                    if block_chunks == 0 {
                        chunks.push(UpdateFileChunk::default());
                        block_chunks += 1;
                    }
                    awaiting_move = false;
                    if let Some(chunk) = chunks.last_mut() {
                        chunk.push_context_line(line_to_add.to_string());
                    }
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if let Some(line_to_add) = line.strip_prefix('+') {
                    if block_chunks == 0 {
                        chunks.push(UpdateFileChunk::default());
                        block_chunks += 1;
                    }
                    awaiting_move = false;
                    if let Some(chunk) = chunks.last_mut() {
                        chunk.new_lines.push(line_to_add.to_string());
                    }
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if let Some(line_to_remove) = line.strip_prefix('-') {
                    if block_chunks == 0 {
                        chunks.push(UpdateFileChunk::default());
                        block_chunks += 1;
                    }
                    awaiting_move = false;
                    if let Some(chunk) = chunks.last_mut() {
                        chunk.old_lines.push(line_to_remove.to_string());
                    }
                    self.state.mode = StreamingParserMode::UpdateFile {
                        hunk_line_number,
                        target_index,
                        block_chunks,
                        awaiting_move,
                        coalesced,
                    };
                    return Ok(());
                }

                if chunks
                    .last()
                    .is_some_and(|chunk| !chunk.old_lines.is_empty() || !chunk.new_lines.is_empty())
                {
                    return Err(InvalidHunkError {
                        message: format!(
                            "Expected update hunk to start with a @@ context marker, got: '{line}'"
                        ),
                        line_number: self.line_number,
                    });
                }
                Err(InvalidHunkError {
                    message: format!(
                        "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::EndedPatch => {
                if trimmed.is_empty() {
                    Ok(())
                } else {
                    Err(InvalidPatchError(
                        "The last line of the patch must be '*** End Patch'".to_string(),
                    ))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn test_streaming_patch_parser_streams_complete_lines_before_end_patch() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Add File: src/hello.txt\n+hello\n+wor"),
            Ok(vec![AddFile {
                path: PathBuf::from("src/hello.txt"),
                contents: "hello\n".to_string(),
            }])
        );
        assert_eq!(
            parser.push_delta("ld\n"),
            Ok(vec![AddFile {
                path: PathBuf::from("src/hello.txt"),
                contents: "hello\nworld\n".to_string(),
            }])
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Update File: src/old.rs\n*** Move to: src/new.rs\n@@\n-old\n+new\n",
            ),
            Ok(vec![UpdateFile {
                path: PathBuf::from("src/old.rs"),
                move_path: Some(PathBuf::from("src/new.rs")),
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["old".to_string()],
                    new_lines: vec!["new".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Delete File: gone.txt"),
            Ok(Vec::new())
        );
        assert_eq!(
            parser.push_delta("\n"),
            Ok(vec![DeleteFile {
                path: PathBuf::from("gone.txt"),
            }])
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Add File: src/one.txt\n+one\n*** Delete File: src/two.txt\n",
            ),
            Ok(vec![
                AddFile {
                    path: PathBuf::from("src/one.txt"),
                    contents: "one\n".to_string(),
                },
                DeleteFile {
                    path: PathBuf::from("src/two.txt"),
                },
            ])
        );
    }

    #[test]
    fn test_streaming_patch_parser_environment_id_mode() {
        let patch = "\
*** Begin Patch
*** Environment ID: remote
*** Add File: src/hello.txt
+hello
*** End Patch
";

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(patch),
            Ok(vec![AddFile {
                path: PathBuf::from("src/hello.txt"),
                contents: "hello\n".to_string(),
            }])
        );
        assert_eq!(parser.environment_id(), Some("remote"));

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Environment ID: first\n*** Environment ID: second\n",
            ),
            Err(InvalidPatchError(
                "apply_patch environment_id cannot be specified more than once".to_string(),
            ))
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Environment ID:   \n"),
            Err(InvalidPatchError(
                "apply_patch environment_id cannot be empty".to_string(),
            ))
        );
    }

    #[test]
    fn test_streaming_patch_parser_large_patch_split_by_character() {
        let patch = "\
*** Begin Patch
*** Add File: docs/release-notes.md
+# Release notes
+
+## CLI
+- Surface apply_patch progress while arguments stream.
+- Keep final patch application gated on the completed tool call.
+- Include file summaries in the progress event payload.
*** Update File: src/config.rs
@@ impl Config
-    pub apply_patch_progress: bool,
+    pub stream_apply_patch_progress: bool,
     pub include_diagnostics: bool,
@@ fn default_progress_interval()
-    Duration::from_millis(500)
+    Duration::from_millis(250)
*** Delete File: src/legacy_patch_progress.rs
*** Update File: crates/cli/src/main.rs
*** Move to: crates/cli/src/bin/codex.rs
@@ fn run()
-    let args = Args::parse();
-    dispatch(args)
+    let cli = Cli::parse();
+    dispatch(cli)
*** Add File: tests/fixtures/apply_patch_progress.json
+{
+  \"type\": \"apply_patch_progress\",
+  \"hunks\": [
+    { \"operation\": \"add\", \"path\": \"docs/release-notes.md\" },
+    { \"operation\": \"update\", \"path\": \"src/config.rs\" }
+  ]
+}
*** Update File: README.md
@@ Development workflow
 Build the Rust workspace before opening a pull request.
+When touching streamed tool calls, include parser coverage for partial input.
+Prefer tests that exercise the exact event payload shape.
*** Delete File: docs/old-apply-patch-progress.md
*** End Patch";

        let mut parser = StreamingPatchParser::default();
        let mut max_hunk_count = 0;
        let mut saw_hunk_counts = Vec::new();
        let mut hunks = Vec::new();
        for ch in patch.chars() {
            let updated_hunks = parser.push_delta(&ch.to_string()).unwrap();
            if !updated_hunks.is_empty() {
                let hunk_count = updated_hunks.len();
                assert!(
                    hunk_count >= max_hunk_count,
                    "hunk count should never decrease while streaming: {hunk_count} < {max_hunk_count}",
                );
                if hunk_count > max_hunk_count {
                    saw_hunk_counts.push(hunk_count);
                    max_hunk_count = hunk_count;
                }
                hunks = updated_hunks;
            }
        }

        assert_eq!(saw_hunk_counts, vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(hunks.len(), 7);
        assert_eq!(
            hunks
                .iter()
                .map(|hunk| match hunk {
                    AddFile { .. } => "add",
                    DeleteFile { .. } => "delete",
                    UpdateFile {
                        move_path: Some(_), ..
                    } => "move-update",
                    UpdateFile {
                        move_path: None, ..
                    } => "update",
                })
                .collect::<Vec<_>>(),
            vec![
                "add",
                "update",
                "delete",
                "move-update",
                "add",
                "update",
                "delete"
            ]
        );
    }

    #[test]
    fn test_streaming_patch_parser_keeps_indented_update_markers_as_context_lines() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "\
*** Begin Patch
*** Update File: a.txt
@@
-old a
+new a
 *** Update File: b.txt
@@
-old b
+new b
*** End Patch
",
            ),
            Ok(vec![UpdateFile {
                path: PathBuf::from("a.txt"),
                move_path: None,
                chunks: vec![
                    UpdateFileChunk {
                        change_context: None,
                        old_lines: vec!["old a".to_string(), "*** Update File: b.txt".to_string()],
                        new_lines: vec!["new a".to_string(), "*** Update File: b.txt".to_string()],
                        context_line_indices: vec![(1, 1)],
                        is_end_of_file: false,
                    },
                    UpdateFileChunk {
                        change_context: None,
                        old_lines: vec!["old b".to_string()],
                        new_lines: vec!["new b".to_string()],
                        context_line_indices: vec![],
                        is_end_of_file: false,
                    },
                ],
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_preserves_bare_empty_update_lines() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "\
*** Begin Patch
*** Update File: file.txt
@@
 context before

 context after
*** End Patch
",
            ),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    // The normal parser treats a bare empty line in an update hunk as an
                    // empty context line. Preserve that leniency in the streaming parser.
                    old_lines: vec![
                        "context before".to_string(),
                        String::new(),
                        "context after".to_string(),
                    ],
                    new_lines: vec![
                        "context before".to_string(),
                        String::new(),
                        "context after".to_string(),
                    ],
                    context_line_indices: vec![(0, 0), (1, 1), (2, 2)],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_ignores_empty_lines_after_end_of_file() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Update File: file.txt\n@@\n+quux\n*** End of File\n\n*** End Patch\n",
            ),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: Vec::new(),
                    new_lines: vec!["quux".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: true,
                }],
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_matches_line_ending_behavior() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\r\n*** Update File: file.txt\r\n@@\r\n-old\r\n+new\r\n*** End Patch\r\n"),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["old".to_string()],
                    new_lines: vec!["new".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\r\n*** Update File: file.txt\r\n@@\r\n-old\r\r\n+new\r\n*** End Patch\r\n"),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["old\r".to_string()],
                    new_lines: vec!["new".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_finish_processes_final_line_without_newline() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch"),
            Ok(vec![AddFile {
                path: PathBuf::from("file.txt"),
                contents: "hello\n".to_string(),
            }])
        );
        assert_eq!(
            parser.finish(),
            Ok(vec![AddFile {
                path: PathBuf::from("file.txt"),
                contents: "hello\n".to_string(),
            }])
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n *** End Patch",
            ),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["old".to_string()],
                    new_lines: vec!["new".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );
        assert_eq!(
            parser.finish(),
            Ok(vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![UpdateFileChunk {
                    change_context: None,
                    old_lines: vec!["old".to_string()],
                    new_lines: vec!["new".to_string()],
                    context_line_indices: vec![],
                    is_end_of_file: false,
                }],
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_finish_requires_end_patch() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Add File: file.txt\n+hello\n"),
            Ok(vec![AddFile {
                path: PathBuf::from("file.txt"),
                contents: "hello\n".to_string(),
            }])
        );
        assert_eq!(
            parser.finish(),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ))
        );
    }

    #[test]
    fn test_streaming_patch_parser_rejects_content_after_end_patch() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch\nextra\n",
            ),
            Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ))
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Add File: file.txt\n+hello\n*** End Patch\n \t\n",
            ),
            Ok(vec![AddFile {
                path: PathBuf::from("file.txt"),
                contents: "hello\n".to_string(),
            }])
        );
    }

    #[test]
    fn test_streaming_patch_parser_returns_errors() {
        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("bad\n"),
            Err(InvalidPatchError(
                "The first line of the patch must be '*** Begin Patch'".to_string(),
            ))
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(parser.push_delta("*** Begin Patch\n"), Ok(Vec::new()));
        assert_eq!(
            parser.push_delta("bad\n"),
            Err(InvalidHunkError {
                message: "'bad' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'"
                    .to_string(),
                line_number: 2,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Add File: file.txt\nbad\n"),
            Err(InvalidHunkError {
                message: "'bad' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'"
                    .to_string(),
                line_number: 3,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Delete File: file.txt\nbad\n"),
            Err(InvalidHunkError {
                message: "'bad' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'"
                    .to_string(),
                line_number: 3,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Update File: file.txt\n*** End Patch\n"),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'file.txt' is empty".to_string(),
                line_number: 2,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Update File: old.txt\n*** Move to: new.txt\n*** Delete File: other.txt\n",
            ),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'old.txt' is empty".to_string(),
                line_number: 2,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Update File: file.txt\n@@\n*** End Patch\n"),
            Err(InvalidHunkError {
                message: "Update hunk does not contain any lines".to_string(),
                line_number: 4,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Update File: file.txt\n@@\n*** End of File\n"),
            Err(InvalidHunkError {
                message: "Update hunk does not contain any lines".to_string(),
                line_number: 4,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Update File: file.txt\n@@\n@@\n"),
            Err(InvalidHunkError {
                message: "Unexpected line found in update hunk: '@@'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                    .to_string(),
                line_number: 4,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta("*** Begin Patch\n*** Update File: file.txt\n@@\n-old\nbad\n"),
            Err(InvalidHunkError {
                message: "Expected update hunk to start with a @@ context marker, got: 'bad'"
                    .to_string(),
                line_number: 5,
            })
        );

        let mut parser = StreamingPatchParser::default();
        assert_eq!(
            parser.push_delta(
                "*** Begin Patch\n*** Update File: file.txt\n@@\n*** Update File: other.txt\n",
            ),
            Err(InvalidHunkError {
                message: "Unexpected line found in update hunk: '*** Update File: other.txt'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                    .to_string(),
                line_number: 4,
            })
        );
    }

    /// Parses `patch` with the streaming parser and returns the resulting hunks.
    fn parse_streaming(patch: &str) -> Result<Vec<Hunk>, ParseError> {
        let mut parser = StreamingPatchParser::default();
        parser.push_delta(patch)?;
        parser.finish()
    }

    fn chunk(
        change_context: Option<&str>,
        old_lines: &[&str],
        new_lines: &[&str],
    ) -> UpdateFileChunk {
        UpdateFileChunk {
            change_context: change_context.map(str::to_string),
            old_lines: old_lines.iter().map(ToString::to_string).collect(),
            new_lines: new_lines.iter().map(ToString::to_string).collect(),
            context_line_indices: Vec::new(),
            is_end_of_file: false,
        }
    }

    #[test]
    fn test_parse_unified_diff_hunk_header() {
        // Headers with and without line counts.
        assert_eq!(
            parse_unified_diff_hunk_header("@@ -10,5 +10,6 @@"),
            Some(None)
        );
        assert_eq!(parse_unified_diff_hunk_header("@@ -1 +1 @@"), Some(None));
        assert_eq!(parse_unified_diff_hunk_header("@@ -1,2 +3 @@"), Some(None));
        // Headers with trailing context.
        assert_eq!(
            parse_unified_diff_hunk_header("@@ -10,5 +10,6 @@ fn foo()"),
            Some(Some("fn foo()"))
        );
        // Malformed headers are not unified-diff headers.
        assert_eq!(parse_unified_diff_hunk_header("@@ -a +b @@"), None);
        assert_eq!(
            parse_unified_diff_hunk_header("@@ -1,2 +1,2 @@trailing_no_space"),
            None
        );
        assert_eq!(parse_unified_diff_hunk_header("@@ impl Config"), None);
        assert_eq!(parse_unified_diff_hunk_header("@@"), None);
    }

    #[test]
    fn test_streaming_patch_parser_normalizes_unified_diff_hunk_headers() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -10,5 +10,6 @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(None, &["old"], &["new"])],
            }]
        );

        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -1 +1 @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(None, &["old"], &["new"])],
            }]
        );

        // The trailing text of a unified-diff header is kept as the change context.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -10,5 +10,6 @@ fn foo()\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(Some("fn foo()"), &["old"], &["new"])],
            }]
        );

        // A trailing space after the closing `@@` does not introduce a context.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -10,5 +10,6 @@ \n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(None, &["old"], &["new"])],
            }]
        );
    }

    #[test]
    fn test_streaming_patch_parser_keeps_non_unified_change_contexts() {
        // Non-unified `@@ <context>` headers keep their existing behavior.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ impl Config\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(Some("impl Config"), &["old"], &["new"])],
            }]
        );

        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ def f():\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(Some("def f():"), &["old"], &["new"])],
            }]
        );

        // Bare `@@` headers have no change context.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(None, &["old"], &["new"])],
            }]
        );

        // Malformed unified-diff-looking headers fall back to `@@ <context>` handling.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -1,2 +1,2 @@trailing_no_space\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(
                    Some("-1,2 +1,2 @@trailing_no_space"),
                    &["old"],
                    &["new"]
                )],
            }]
        );

        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: file.txt\n\
             @@ -a +b @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("file.txt"),
                move_path: None,
                chunks: vec![chunk(Some("-a +b @@"), &["old"], &["new"])],
            }]
        );
    }

    #[test]
    fn test_streaming_patch_parser_coalesces_adjacent_update_file_blocks() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** Update File: a.txt\n\
             @@\n\
             -older\n\
             +newer\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("a.txt"),
                move_path: None,
                chunks: vec![
                    chunk(None, &["old"], &["new"]),
                    chunk(None, &["older"], &["newer"]),
                ],
            }]
        );
    }

    #[test]
    fn test_streaming_patch_parser_coalesces_non_adjacent_update_file_blocks() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** Update File: b.txt\n\
             @@\n\
             -old b\n\
             +new b\n\
             *** Update File: a.txt\n\
             @@\n\
             -older\n\
             +newer\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![
                        chunk(None, &["old"], &["new"]),
                        chunk(None, &["older"], &["newer"]),
                    ],
                },
                UpdateFile {
                    path: PathBuf::from("b.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old b"], &["new b"])],
                },
            ]
        );
    }

    #[test]
    fn test_streaming_patch_parser_coalesces_update_block_after_end_of_file() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             +quux\n\
             *** End of File\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![UpdateFile {
                path: PathBuf::from("a.txt"),
                move_path: None,
                chunks: vec![
                    UpdateFileChunk {
                        change_context: None,
                        old_lines: Vec::new(),
                        new_lines: vec!["quux".to_string()],
                        context_line_indices: Vec::new(),
                        is_end_of_file: true,
                    },
                    chunk(None, &["old"], &["new"]),
                ],
            }]
        );
    }

    #[test]
    fn test_streaming_patch_parser_keeps_move_conflicts_as_separate_hunks() {
        // `*** Move to:` on the second block keeps both hunks so that verification
        // can report `multiple operations target <path>`.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** Update File: a.txt\n\
             *** Move to: b.txt\n\
             @@\n\
             -older\n\
             +newer\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old"], &["new"])],
                },
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: Some(PathBuf::from("b.txt")),
                    chunks: vec![chunk(None, &["older"], &["newer"])],
                },
            ]
        );

        // `*** Move to:` on the first block also keeps both hunks.
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             *** Move to: b.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** Update File: a.txt\n\
             @@\n\
             -older\n\
             +newer\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: Some(PathBuf::from("b.txt")),
                    chunks: vec![chunk(None, &["old"], &["new"])],
                },
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["older"], &["newer"])],
                },
            ]
        );
    }

    #[test]
    fn test_streaming_patch_parser_does_not_coalesce_add_or_delete_collisions() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Add File: a.txt\n\
             +content\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                AddFile {
                    path: PathBuf::from("a.txt"),
                    contents: "content\n".to_string(),
                },
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old"], &["new"])],
                },
            ]
        );

        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Delete File: a.txt\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                DeleteFile {
                    path: PathBuf::from("a.txt"),
                },
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old"], &["new"])],
                },
            ]
        );

        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** Delete File: a.txt\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(
            hunks,
            vec![
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old"], &["new"])],
                },
                DeleteFile {
                    path: PathBuf::from("a.txt"),
                },
            ]
        );
    }

    #[test]
    fn test_streaming_patch_parser_rejects_empty_repeated_update_file_block() {
        assert_eq!(
            parse_streaming(
                "*** Begin Patch\n\
                 *** Update File: a.txt\n\
                 @@\n\
                 -old\n\
                 +new\n\
                 *** Update File: a.txt\n\
                 *** End Patch\n",
            ),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'a.txt' is empty".to_string(),
                line_number: 6,
            })
        );

        assert_eq!(
            parse_streaming(
                "*** Begin Patch\n\
                 *** Update File: a.txt\n\
                 @@\n\
                 -old\n\
                 +new\n\
                 *** Update File: a.txt\n\
                 *** Add File: b.txt\n\
                 +b\n\
                 *** End Patch\n",
            ),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'a.txt' is empty".to_string(),
                line_number: 6,
            })
        );

        // An empty first block is still rejected before the repeat is coalesced.
        assert_eq!(
            parse_streaming(
                "*** Begin Patch\n\
                 *** Update File: a.txt\n\
                 *** Update File: a.txt\n\
                 @@\n\
                 -old\n\
                 +new\n\
                 *** End Patch\n",
            ),
            Err(InvalidHunkError {
                message: "Update file hunk for path 'a.txt' is empty".to_string(),
                line_number: 2,
            })
        );
    }

    #[test]
    fn test_streaming_patch_parser_coalesced_stream_keeps_hunk_count_monotonic() {
        let patch = "\
*** Begin Patch
*** Update File: a.txt
@@
-old
+new
*** Update File: b.txt
@@
-old b
+new b
*** Update File: a.txt
@@
-older
+newer
*** End Patch";

        let mut parser = StreamingPatchParser::default();
        let mut max_hunk_count = 0;
        let mut saw_hunk_counts = Vec::new();
        let mut hunks = Vec::new();
        for ch in patch.chars() {
            let updated_hunks = parser.push_delta(&ch.to_string()).unwrap();
            if !updated_hunks.is_empty() {
                let hunk_count = updated_hunks.len();
                assert!(
                    hunk_count >= max_hunk_count,
                    "hunk count should never decrease while streaming: {hunk_count} < {max_hunk_count}",
                );
                if hunk_count > max_hunk_count {
                    saw_hunk_counts.push(hunk_count);
                    max_hunk_count = hunk_count;
                }
                hunks = updated_hunks;
            }
        }

        assert_eq!(saw_hunk_counts, vec![1, 2]);
        assert_eq!(hunks.len(), 2);
        assert_eq!(
            hunks,
            vec![
                UpdateFile {
                    path: PathBuf::from("a.txt"),
                    move_path: None,
                    chunks: vec![
                        chunk(None, &["old"], &["new"]),
                        chunk(None, &["older"], &["newer"]),
                    ],
                },
                UpdateFile {
                    path: PathBuf::from("b.txt"),
                    move_path: None,
                    chunks: vec![chunk(None, &["old b"], &["new b"])],
                },
            ]
        );
    }

    #[test]
    fn test_streaming_patch_parser_move_conflict_after_eof_and_mid_chunk_move_rejection() {
        let hunks = parse_streaming(
            "*** Begin Patch\n\
             *** Update File: a.txt\n\
             @@\n\
             -old\n\
             +new\n\
             *** End of File\n\
             *** Update File: a.txt\n\
             *** Move to: b.txt\n\
             @@\n\
             -x\n\
             +y\n\
             *** End Patch\n",
        )
        .unwrap();
        assert_eq!(hunks.len(), 2);

        assert_eq!(
            parse_streaming(
                "*** Begin Patch\n\
                 *** Update File: a.txt\n\
                 -old\n\
                 *** Move to: b.txt\n",
            ),
            Err(InvalidHunkError {
                message: "Expected update hunk to start with a @@ context marker, got: '*** Move to: b.txt'"
                    .to_string(),
                line_number: 4,
            })
        );
    }
}
