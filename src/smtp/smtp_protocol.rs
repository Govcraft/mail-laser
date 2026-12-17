//! Implements the state machine and command handling logic for the SMTP protocol.
//!
//! This module defines the states of an SMTP conversation (`SmtpState`),
//! manages reading commands and writing responses over a `TcpStream`,
//! and parses basic SMTP commands, transitioning the state accordingly.

use anyhow::Result;
use log::{debug, warn}; // Add warn
use mailparse::{addrparse, MailAddr}; // Add mailparse imports
                                      // Keep only used IO traits/types
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use std::env;

// Remove unused TcpStream import

/// Represents the possible states during an SMTP session.
///
/// The protocol handler transitions between these states based on the commands received.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum SmtpState {
    /// Initial state immediately after connection, before any greeting.
    Initial,
    /// State after the server has sent the initial greeting (220). Client should send HELO/EHLO.
    Greeted,
    /// State after a valid `MAIL FROM` command has been received. Client should send RCPT TO.
    MailFrom,
    /// State after at least one valid `RCPT TO` command has been received. Client can send more RCPT TO or DATA.
    RcptTo,
    /// State after a `DATA` command has been received and acknowledged (354). Client sends email content.
    Data,
}

/// Manages the state and I/O for a single SMTP client connection.
///
/// Encapsulates buffered reading and writing on the underlying `TcpStream`
/// and tracks the current `SmtpState` of the conversation.
///
/// It's generic over the Reader (`R`) and Writer (`W`) types to allow
/// for testing with mocks.
pub struct SmtpProtocol<R, W>
where
    R: AsyncBufReadExt + Unpin, // Reader must support buffered async reading
    W: AsyncWriteExt + Unpin,   // Writer must support async writing
{
    reader: R, // Use the generic reader type
    writer: W, // Use the generic writer type
    state: SmtpState,
    max_message_size_bytes: u64,
}

// Implementation block now needs the generic parameters and bounds.
impl<R, W> SmtpProtocol<R, W>
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    /// Creates a new `SmtpProtocol` handler using the provided reader and writer.
    ///
    /// Initializes the state to `SmtpState::Initial`. `max_message_size_bytes`
    /// is advertised in the EHLO `SIZE` extension.
    pub fn new(reader: R, writer: W, max_message_size_bytes: u64) -> Self {
        SmtpProtocol {
            reader,
            writer,
            state: SmtpState::Initial,
            max_message_size_bytes,
        }
    }

    /// Sends the initial SMTP greeting (220) to the client.
    ///
    /// This should be called immediately after establishing a connection.
    /// Transitions the state implicitly (caller should expect `Greeted` state next).
    pub async fn send_greeting(&mut self) -> Result<()> {
    // Liest die Variable zur Laufzeit oder nutzt einen Standardwert
    let greeting = env::var("SMTP_GREETING")
        .unwrap_or_else(|_| "220 MailLaser SMTP Server Ready".to_string());

    self.write_line(&greeting).await
   }

    /// Processes a single command line received from the client.
    ///
    /// Parses the command based on the current `SmtpState`, sends the appropriate
    /// response code, updates the internal state, and returns an `SmtpCommandResult`
    /// indicating the outcome or necessary follow-up action.
    ///
    /// # Arguments
    ///
    /// * `line` - The command line string received from the client (excluding CRLF).
    ///
    /// # Returns
    ///
    /// A `Result` containing an `SmtpCommandResult` on success, or an error if
    /// writing the response fails.
    pub async fn process_command(&mut self, line: &str) -> Result<SmtpCommandResult> {
        // Log the command being processed and the state *before* processing.
        debug!("SMTP({:?}): Processing command: {:?}", self.state, line);

        match self.state {
            SmtpState::Initial => {
                // Expect HELO or EHLO after connection.
                let upper_line = line.to_uppercase(); // Avoid repeated conversions
                if upper_line.starts_with("HELO") {
                    let domain = line.split_whitespace().nth(1).unwrap_or("client");
                    let domain_owned = domain.to_string();
                    self.write_line("250 MailLaser").await?;
                    self.state = SmtpState::Greeted;
                    Ok(SmtpCommandResult::Helo(domain_owned))
                } else if upper_line.starts_with("EHLO") {
                    // Respond to EHLO, advertising SIZE and STARTTLS.
                    let domain = line.split_whitespace().nth(1).unwrap_or("client");
                    let domain_owned = domain.to_string();
                    self.write_line(&format!("250-MailLaser greets {}", domain))
                        .await?;
                    self.write_line(&format!("250-SIZE {}", self.max_message_size_bytes))
                        .await?;
                    self.write_line("250 STARTTLS").await?;
                    self.state = SmtpState::Greeted;
                    Ok(SmtpCommandResult::Helo(domain_owned))
                } else if line.to_uppercase().starts_with("QUIT") {
                    self.write_line("221 Bye").await?;
                    Ok(SmtpCommandResult::Quit)
                } else {
                    // Command out of sequence or unrecognized.
                    self.write_line("500 Command not recognized or out of sequence")
                        .await?;
                    Ok(SmtpCommandResult::Continue)
                }
            }
            SmtpState::Greeted => {
                // Expect MAIL FROM or STARTTLS after greeting.
                let upper_line = line.to_uppercase(); // Avoid repeated conversions
                if upper_line.starts_with("MAIL FROM:") {
                    self.handle_mail_from(line).await
                } else if upper_line.starts_with("STARTTLS") {
                    // Handle STARTTLS command
                    self.write_line("220 Go ahead").await?;
                    // State remains Greeted; the caller handles the TLS upgrade.
                    Ok(SmtpCommandResult::StartTls)
                } else if upper_line.starts_with("QUIT") {
                    self.write_line("221 Bye").await?;
                    Ok(SmtpCommandResult::Quit)
                } else {
                    self.write_line(
                        "503 Bad sequence of commands (expected MAIL FROM or STARTTLS)",
                    )
                    .await?;
                    Ok(SmtpCommandResult::Continue)
                }
            }
            SmtpState::MailFrom => {
                // Expect RCPT TO after MAIL FROM.
                if line.to_uppercase().starts_with("RCPT TO:") {
                    self.handle_rcpt_to(line).await
                } else if line.to_uppercase().starts_with("QUIT") {
                    self.write_line("221 Bye").await?;
                    Ok(SmtpCommandResult::Quit)
                } else {
                    self.write_line("503 Bad sequence of commands (expected RCPT TO)")
                        .await?;
                    Ok(SmtpCommandResult::Continue)
                }
            }
            SmtpState::RcptTo => {
                // Expect DATA or another RCPT TO after RCPT TO.
                if line.to_uppercase().starts_with("DATA") {
                    self.write_line("354 Start mail input; end with <CRLF>.<CRLF>")
                        .await?;
                    self.state = SmtpState::Data;
                    Ok(SmtpCommandResult::DataStart)
                } else if line.to_uppercase().starts_with("RCPT TO:") {
                    // Allow multiple recipients. State remains RcptTo.
                    self.handle_rcpt_to(line).await
                } else if line.to_uppercase().starts_with("QUIT") {
                    self.write_line("221 Bye").await?;
                    Ok(SmtpCommandResult::Quit)
                } else {
                    self.write_line("503 Bad sequence of commands (expected DATA or RCPT TO)")
                        .await?;
                    Ok(SmtpCommandResult::Continue)
                }
            }
            SmtpState::Data => {
                // Expect email content lines or the end-of-data marker ".".
                if line == "." {
                    // Caller responds (250 OK, 550, 552, etc.) based on parse + policy.
                    self.state = SmtpState::Greeted;
                    Ok(SmtpCommandResult::DataEnd)
                } else {
                    // Pass the line content up to the caller.
                    Ok(SmtpCommandResult::DataLine(line.to_string()))
                }
            }
        }
    }

    /// Reads a single line (terminated by CRLF) from the client stream.
    ///
    /// Returns an empty string if the connection is closed (EOF).
    /// Trims the trailing CRLF from the returned string.
    pub async fn read_line(&mut self) -> Result<String> {
        let mut buffer = String::new();
        // Read until \n, including the delimiter.
        let bytes_read = self.reader.read_line(&mut buffer).await?;

        if bytes_read == 0 {
            // Connection closed by peer.
            Ok(String::new())
        } else {
            // Trim trailing CRLF or LF before returning.
            // Use array pattern suggested by clippy for conciseness
            let line = buffer.trim_end_matches(['\r', '\n']).to_string();
            debug!("SMTP Read: {}", line);
            Ok(line)
        }
    }

    /// Writes a single line (appending CRLF) to the client stream.
    ///
    /// Flushes the write buffer to ensure the line is sent immediately.
    pub async fn write_line(&mut self, line: &str) -> Result<()> {
        debug!("SMTP Write: {}", line);
        self.writer
            .write_all(format!("{}\r\n", line).as_bytes())
            .await?;
        self.writer.flush().await?; // Ensure data is sent over the network.
        Ok(())
    }

    /// Handles `MAIL FROM:<path> [SP esmtp-param ...]`.
    ///
    /// On success the state advances to `MailFrom` and the caller replies (250 OK
    /// or 550) after running authorization. An unparseable path or a malformed
    /// `SIZE` value gets `501`; a declared `SIZE` above the configured maximum
    /// gets `552` (RFC 1870). Every other parameter is ignored. On rejection the
    /// state is left unchanged so the client can retry.
    async fn handle_mail_from(&mut self, line: &str) -> Result<SmtpCommandResult> {
        let parsed = split_envelope_argument(line)
            .and_then(|(path, params)| mailbox_from_path(path, line).map(|email| (email, params)));
        let Some((email, params)) = parsed else {
            self.write_line("501 Syntax error in MAIL FROM parameters")
                .await?;
            return Ok(SmtpCommandResult::Continue);
        };

        match check_size_param(params, self.max_message_size_bytes) {
            SizeCheck::Acceptable => {
                self.state = SmtpState::MailFrom;
                Ok(SmtpCommandResult::MailFrom(email))
            }
            SizeCheck::Malformed => {
                warn!("Malformed SIZE parameter in MAIL FROM line '{}'", line);
                self.write_line("501 Syntax error in MAIL FROM parameters")
                    .await?;
                Ok(SmtpCommandResult::Continue)
            }
            SizeCheck::Exceeds(declared) => {
                warn!(
                    "Rejecting MAIL FROM '{}': declared SIZE {} exceeds max_message_size_bytes ({})",
                    email, declared, self.max_message_size_bytes
                );
                self.write_line("552 5.3.4 Message size exceeds fixed maximum message size")
                    .await?;
                Ok(SmtpCommandResult::Continue)
            }
        }
    }

    /// Handles `RCPT TO:<path> [SP esmtp-param ...]` in both the `MailFrom` and
    /// `RcptTo` states. Parameters (e.g. `NOTIFY=NEVER`) are ignored.
    ///
    /// On success the state is `RcptTo` and the caller replies (250 or 550) after
    /// checking the recipient; an unparseable path gets `501`.
    async fn handle_rcpt_to(&mut self, line: &str) -> Result<SmtpCommandResult> {
        if let Some(email) = self.extract_email(line) {
            self.state = SmtpState::RcptTo;
            Ok(SmtpCommandResult::RcptTo(email))
        } else {
            self.write_line("501 Syntax error in RCPT TO parameters")
                .await?;
            Ok(SmtpCommandResult::Continue)
        }
    }

    /// Extracts the email address from a MAIL FROM or RCPT TO command line.
    ///
    /// Only the path is parsed: ESMTP parameters after it (RFC 5321 §4.1.2, such
    /// as `SIZE=68311` or `NOTIFY=NEVER`) are split off first. Expects input like
    /// "MAIL FROM:<user@example.com> SIZE=1000" or "RCPT TO:<Name <user@example.com>>".
    fn extract_email(&self, line: &str) -> Option<String> {
        split_envelope_argument(line).and_then(|(path, _params)| mailbox_from_path(path, line))
    }

    /// Returns the current `SmtpState` of the protocol handler.
    pub fn get_state(&self) -> SmtpState {
        self.state
    }
}

/// Splits a MAIL FROM / RCPT TO command line into `(path, parameters)` using
/// the text after the first `:`. Returns `None` when the line has no `:`.
fn split_envelope_argument(line: &str) -> Option<(&str, &str)> {
    line.split_once(':')
        .map(|(_verb, argument)| split_path_and_params(argument))
}

/// Splits a MAIL FROM / RCPT TO argument into `(path, parameters)`.
///
/// RFC 5321 §4.1.2 defines the argument as `<path> [SP esmtp-param *(SP esmtp-param)]`,
/// so a bracketed path ends at the `>` that closes its opening `<`. Nested
/// brackets (the tolerated `<Name <user@example.com>>` form) and brackets inside
/// quoted local parts do not end it early. An un-bracketed path ends at the first
/// whitespace. An unterminated `<` yields the whole argument as the path, so the
/// address parser rejects it.
fn split_path_and_params(argument: &str) -> (&str, &str) {
    let argument = argument.trim();
    let path_end = if argument.starts_with('<') {
        closing_bracket_index(argument).map(|index| index + '>'.len_utf8())
    } else {
        argument.find(char::is_whitespace)
    };
    match path_end {
        Some(end) => {
            let (path, params) = argument.split_at(end);
            (path, params.trim_start())
        }
        None => (argument, ""),
    }
}

/// Byte index of the `>` that balances the leading `<` of `path`, skipping
/// brackets inside double-quoted strings. `None` when the path is unterminated.
fn closing_bracket_index(path: &str) -> Option<usize> {
    let mut depth: usize = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, ch) in path.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '<' if !in_quotes => depth += 1,
            '>' if !in_quotes => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parses the mailbox out of a MAIL FROM / RCPT TO path, logging why on failure.
///
/// Uses `mailparse::addrparse` to handle addresses with or without display
/// names. `line` is the full command line and is only used in log messages.
fn mailbox_from_path(path: &str, line: &str) -> Option<String> {
    // Remove outer angle brackets if present, as addrparse expects the raw address spec.
    let spec_to_parse = path
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(path);

    match addrparse(spec_to_parse) {
        Ok(addrs) => {
            // Get the actual email address from the first parsed address.
            addrs.first().and_then(|mail_addr| {
                match mail_addr {
                    MailAddr::Single(spec) => Some(spec.addr.clone()),
                    // Group addresses aren't typically valid in MAIL FROM/RCPT TO,
                    // but handle defensively by returning None.
                    MailAddr::Group(_) => {
                        warn!(
                            "Unexpected group address found in MAIL FROM/RCPT TO: {}",
                            spec_to_parse
                        );
                        None
                    }
                }
            })
        }
        Err(e) => {
            warn!(
                "Failed to parse address spec '{}' from line '{}': {}",
                spec_to_parse, line, e
            );
            None // Treat parse failure as address not found.
        }
    }
}

/// One ESMTP parameter, `esmtp-keyword ["=" esmtp-value]` (RFC 5321 §4.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EsmtpParam<'a> {
    keyword: &'a str,
    value: Option<&'a str>,
}

impl<'a> EsmtpParam<'a> {
    /// Splits a single parameter token at its first `=`. The value is kept
    /// verbatim, so `AUTH=<>` stays an inert parameter rather than a path.
    fn parse(token: &'a str) -> Self {
        match token.split_once('=') {
            Some((keyword, value)) => Self {
                keyword,
                value: Some(value),
            },
            None => Self {
                keyword: token,
                value: None,
            },
        }
    }

    /// ESMTP keywords are case-insensitive.
    fn is(&self, keyword: &str) -> bool {
        self.keyword.eq_ignore_ascii_case(keyword)
    }
}

/// Iterates the whitespace-separated ESMTP parameters that follow a path.
fn esmtp_params(params: &str) -> impl Iterator<Item = EsmtpParam<'_>> {
    params.split_whitespace().map(EsmtpParam::parse)
}

/// Outcome of checking a MAIL FROM `SIZE` parameter (RFC 1870) against the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeCheck {
    /// No `SIZE` parameter, or the declared size is within the limit.
    Acceptable,
    /// `SIZE` is present but has no value or a value that is not decimal digits.
    Malformed,
    /// The declared size exceeds the configured maximum.
    Exceeds(u64),
}

/// Checks the first `SIZE` parameter in `params` against `max_message_size_bytes`.
/// A size equal to the limit is acceptable.
fn check_size_param(params: &str, max_message_size_bytes: u64) -> SizeCheck {
    let Some(size) = esmtp_params(params).find(|param| param.is("SIZE")) else {
        return SizeCheck::Acceptable;
    };
    match size.value.and_then(parse_size_value) {
        None => SizeCheck::Malformed,
        Some(declared) if declared > max_message_size_bytes => SizeCheck::Exceeds(declared),
        Some(_) => SizeCheck::Acceptable,
    }
}

/// Parses an RFC 1870 `size-value` (decimal digits only, no sign). An all-digit
/// value too large for `u64` saturates, so it trips the limit instead of being
/// reported as malformed.
fn parse_size_value(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(value.parse().unwrap_or(u64::MAX))
}

/// Represents the outcome of processing a single SMTP command line.
///
/// This enum signals to the connection handler what action resulted from
/// processing the command and provides any necessary extracted data (like email addresses).
#[derive(Debug)]
pub enum SmtpCommandResult {
    /// Command processed successfully, continue reading next command.
    Continue,
    /// QUIT command received, connection should be closed.
    Quit,
    /// HELO/EHLO command processed, contains the domain claimed by the client
    /// (or `"client"` when the domain was omitted, matching the EHLO reply fallback).
    /// Needed by SPF verification, which signs over the HELO identity.
    Helo(String),
    /// MAIL FROM command processed, contains the sender's email address.
    MailFrom(String),
    /// RCPT TO command processed, contains the recipient's email address.
    RcptTo(String),
    /// DATA command received, client will start sending email content.
    DataStart,
    /// A line of email content received during the DATA state.
    DataLine(String),
    /// End-of-data marker (`.`) received, email content finished.
    DataEnd,
    /// STARTTLS command received, server should initiate TLS handshake.
    StartTls,
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{self, BufReader, BufWriter}; // Import necessary IO components

    // Helper to create SmtpProtocol with non-functional IO (Empty reader, Sink writer) for state testing.
    // Explicitly type the reader/writer to satisfy the generic bounds.
    fn create_test_protocol() -> SmtpProtocol<BufReader<io::Empty>, BufWriter<io::Sink>> {
        let reader = BufReader::new(io::empty());
        let writer = BufWriter::new(io::sink());

        // Now calling the generic `new` function
        SmtpProtocol::new(reader, writer, 26_214_400)
    }

    // Test existing HELO behavior for baseline
    #[tokio::test]
    async fn test_initial_helo_sets_greeted() {
        let mut protocol = create_test_protocol();
        assert_eq!(protocol.get_state(), SmtpState::Initial);
        // We assume write_line succeeds internally for state tests
        let result = protocol.process_command("HELO example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    // Test existing EHLO behavior for baseline
    #[tokio::test]
    async fn test_initial_ehlo_sets_greeted() {
        let mut protocol = create_test_protocol();
        assert_eq!(protocol.get_state(), SmtpState::Initial);
        // The actual response lines for EHLO will be modified later to include STARTTLS
        let result = protocol.process_command("EHLO example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    // Test STARTTLS command in the correct state (Greeted)
    #[tokio::test]
    async fn test_greeted_starttls_accepted() {
        let mut protocol = create_test_protocol();
        // Manually set the state to Greeted for this test scenario
        protocol.state = SmtpState::Greeted;
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let result = protocol.process_command("STARTTLS").await.unwrap();

        // Expect the StartTls command result
        assert!(
            matches!(result, SmtpCommandResult::StartTls),
            "Expected StartTls result, got {:?}",
            result
        );
        // The state should remain Greeted, as the handshake happens *after* this command response.
        // The connection handler will take over for the TLS part.
        assert_eq!(
            protocol.get_state(),
            SmtpState::Greeted,
            "State should remain Greeted after STARTTLS command"
        );
    }

    // Test STARTTLS command in an incorrect state (e.g., MailFrom)
    #[tokio::test]
    async fn test_mailfrom_starttls_rejected() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::MailFrom; // Set state manually
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);

        let result = protocol.process_command("STARTTLS").await.unwrap();

        // Expect a rejection (Continue means an error response was sent, loop continues)
        assert!(
            matches!(result, SmtpCommandResult::Continue),
            "Expected Continue result for rejected STARTTLS, got {:?}",
            result
        );
        // State should not change due to the invalid command sequence
        assert_eq!(
            protocol.get_state(),
            SmtpState::MailFrom,
            "State should remain MailFrom after rejected STARTTLS"
        );
    }

    // Test STARTTLS command in another incorrect state (e.g., RcptTo)
    #[tokio::test]
    async fn test_rcptto_starttls_rejected() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::RcptTo; // Set state manually
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);

        let result = protocol.process_command("STARTTLS").await.unwrap();

        assert!(
            matches!(result, SmtpCommandResult::Continue),
            "Expected Continue result for rejected STARTTLS, got {:?}",
            result
        );
        assert_eq!(
            protocol.get_state(),
            SmtpState::RcptTo,
            "State should remain RcptTo after rejected STARTTLS"
        );
    }

    // Test STARTTLS command during DATA phase (should be treated as data)
    #[tokio::test]
    async fn test_data_starttls_is_data() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Data; // Set state manually
        assert_eq!(protocol.get_state(), SmtpState::Data);

        let result = protocol.process_command("STARTTLS").await.unwrap();

        // In DATA state, any line not "." is data
        assert!(
            matches!(result, SmtpCommandResult::DataLine(ref line) if line == "STARTTLS"),
            "Expected DataLine result, got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::Data);
    }

    // Test QUIT command works in Greeted state (important for STARTTLS flow)
    #[tokio::test]
    async fn test_greeted_quit() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Greeted;
        let result = protocol.process_command("QUIT").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Quit));
        // State doesn't technically matter after Quit, but it shouldn't change unexpectedly
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    // Note: Testing that EHLO *advertises* STARTTLS requires checking the output buffer,
    // which this mock setup doesn't support. This needs an integration test or a more
    // sophisticated mock writer. We will implement the EHLO change and verify manually/later.

    // --- extract_email tests ---

    #[tokio::test]
    async fn test_extract_email_angle_brackets() {
        let protocol = create_test_protocol();
        let result = protocol.extract_email("MAIL FROM:<user@example.com>");
        assert_eq!(result, Some("user@example.com".to_string()));
    }

    #[tokio::test]
    async fn test_extract_email_plain_address() {
        let protocol = create_test_protocol();
        let result = protocol.extract_email("MAIL FROM:user@example.com");
        assert_eq!(result, Some("user@example.com".to_string()));
    }

    #[tokio::test]
    async fn test_extract_email_with_display_name() {
        let protocol = create_test_protocol();
        let result = protocol.extract_email("MAIL FROM:<John Doe <john@example.com>>");
        assert_eq!(result, Some("john@example.com".to_string()));
    }

    #[tokio::test]
    async fn test_extract_email_malformed() {
        let protocol = create_test_protocol();
        let _result = protocol.extract_email("MAIL FROM:<not-an-email>");
        // mailparse may or may not parse this; the key behavior is it does not panic
        let result2 = protocol.extract_email("MAIL FROM:");
        assert!(result2.is_none(), "Empty address should return None");
    }

    #[tokio::test]
    async fn test_extract_email_rcpt_to() {
        let protocol = create_test_protocol();
        let result = protocol.extract_email("RCPT TO:<recipient@example.com>");
        assert_eq!(result, Some("recipient@example.com".to_string()));
    }

    #[tokio::test]
    async fn test_extract_email_rcpt_to_plain() {
        let protocol = create_test_protocol();
        let result = protocol.extract_email("RCPT TO:recipient@example.com");
        assert_eq!(result, Some("recipient@example.com".to_string()));
    }

    // --- Full state machine walkthrough ---

    #[tokio::test]
    async fn test_full_smtp_transaction() {
        let mut protocol = create_test_protocol();
        assert_eq!(protocol.get_state(), SmtpState::Initial);

        let result = protocol.process_command("HELO example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let result = protocol
            .process_command("MAIL FROM:<sender@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "sender@example.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);

        let result = protocol
            .process_command("RCPT TO:<recipient@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "recipient@example.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);

        let result = protocol.process_command("DATA").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataStart));
        assert_eq!(protocol.get_state(), SmtpState::Data);

        let result = protocol.process_command("Subject: Test").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataLine(ref line) if line == "Subject: Test"));

        let result = protocol.process_command("").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataLine(ref line) if line.is_empty()));

        let result = protocol.process_command("Body of the email").await.unwrap();
        assert!(
            matches!(result, SmtpCommandResult::DataLine(ref line) if line == "Body of the email")
        );

        let result = protocol.process_command(".").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataEnd));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    // --- Case insensitivity tests ---

    #[tokio::test]
    async fn test_lowercase_helo() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("helo example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    #[tokio::test]
    async fn test_lowercase_ehlo() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("ehlo example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    #[tokio::test]
    async fn test_lowercase_mail_from() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Greeted;
        let result = protocol
            .process_command("mail from:<user@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "user@example.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
    }

    #[tokio::test]
    async fn test_lowercase_rcpt_to() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::MailFrom;
        let result = protocol
            .process_command("rcpt to:<user@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "user@example.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);
    }

    #[tokio::test]
    async fn test_lowercase_data() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::RcptTo;
        let result = protocol.process_command("data").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataStart));
        assert_eq!(protocol.get_state(), SmtpState::Data);
    }

    #[tokio::test]
    async fn test_lowercase_quit_initial() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("quit").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Quit));
    }

    #[tokio::test]
    async fn test_mixed_case_commands() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("Helo example.com").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "example.com"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let result = protocol
            .process_command("Mail From:<user@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "user@example.com")
        );

        let result = protocol
            .process_command("Rcpt To:<rcpt@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "rcpt@example.com")
        );

        let result = protocol.process_command("Data").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataStart));
        assert_eq!(protocol.get_state(), SmtpState::Data);
    }

    // --- QUIT in every state ---

    #[tokio::test]
    async fn test_quit_in_initial_state() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("QUIT").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Quit));
    }

    #[tokio::test]
    async fn test_quit_in_mailfrom_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::MailFrom;
        let result = protocol.process_command("QUIT").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Quit));
    }

    #[tokio::test]
    async fn test_quit_in_rcptto_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::RcptTo;
        let result = protocol.process_command("QUIT").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Quit));
    }

    #[tokio::test]
    async fn test_quit_in_data_state_is_data_line() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Data;
        let result = protocol.process_command("QUIT").await.unwrap();
        assert!(
            matches!(result, SmtpCommandResult::DataLine(ref line) if line == "QUIT"),
            "QUIT in Data state should be treated as DataLine, got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::Data);
    }

    // --- DataEnd resets state ---

    #[tokio::test]
    async fn test_data_end_resets_to_greeted() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Data;
        let result = protocol.process_command(".").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataEnd));
        assert_eq!(
            protocol.get_state(),
            SmtpState::Greeted,
            "State should reset to Greeted after DataEnd"
        );
    }

    // --- Invalid/unrecognized commands in each state ---

    #[tokio::test]
    async fn test_invalid_command_initial_state() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("INVALID COMMAND").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::Initial);
    }

    #[tokio::test]
    async fn test_invalid_command_greeted_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Greeted;
        let result = protocol.process_command("INVALID COMMAND").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    #[tokio::test]
    async fn test_invalid_command_mailfrom_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::MailFrom;
        let result = protocol.process_command("INVALID COMMAND").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
    }

    #[tokio::test]
    async fn test_invalid_command_rcptto_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::RcptTo;
        let result = protocol.process_command("INVALID COMMAND").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);
    }

    // --- read_line and write_line with in-memory buffers ---

    #[tokio::test]
    async fn test_read_line_with_cursor() {
        use std::io::Cursor;
        let input = b"HELO example.com\r\n";
        let reader = BufReader::new(Cursor::new(input.to_vec()));
        let writer = BufWriter::new(io::sink());
        let mut protocol = SmtpProtocol::new(reader, writer, 26_214_400);

        let line = protocol.read_line().await.unwrap();
        assert_eq!(line, "HELO example.com");
    }

    #[tokio::test]
    async fn test_read_line_lf_only() {
        use std::io::Cursor;
        let input = b"HELO example.com\n";
        let reader = BufReader::new(Cursor::new(input.to_vec()));
        let writer = BufWriter::new(io::sink());
        let mut protocol = SmtpProtocol::new(reader, writer, 26_214_400);

        let line = protocol.read_line().await.unwrap();
        assert_eq!(line, "HELO example.com");
    }

    #[tokio::test]
    async fn test_read_line_eof_returns_empty() {
        let reader = BufReader::new(io::empty());
        let writer = BufWriter::new(io::sink());
        let mut protocol = SmtpProtocol::new(reader, writer, 26_214_400);

        let line = protocol.read_line().await.unwrap();
        assert_eq!(line, "");
    }

    #[tokio::test]
    async fn test_read_line_multiple_lines() {
        use std::io::Cursor;
        let input = b"HELO example.com\r\nMAIL FROM:<user@test.com>\r\n";
        let reader = BufReader::new(Cursor::new(input.to_vec()));
        let writer = BufWriter::new(io::sink());
        let mut protocol = SmtpProtocol::new(reader, writer, 26_214_400);

        let line1 = protocol.read_line().await.unwrap();
        assert_eq!(line1, "HELO example.com");

        let line2 = protocol.read_line().await.unwrap();
        assert_eq!(line2, "MAIL FROM:<user@test.com>");
    }

    #[tokio::test]
    async fn test_write_line_appends_crlf() {
        use std::io::Cursor;
        let reader = BufReader::new(io::empty());
        let output_buffer = Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, output_buffer, 26_214_400);

        protocol.write_line("250 OK").await.unwrap();

        let written = protocol.writer.get_ref().clone();
        assert_eq!(String::from_utf8(written).unwrap(), "250 OK\r\n");
    }

    // --- EHLO domain extraction ---

    #[tokio::test]
    async fn test_ehlo_without_domain() {
        let mut protocol = create_test_protocol();
        let result = protocol.process_command("EHLO").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "client"));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    #[tokio::test]
    async fn test_ehlo_domain_in_response() {
        use std::io::Cursor;
        let reader = BufReader::new(io::empty());
        let output_buffer = Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, output_buffer, 26_214_400);

        let result = protocol
            .process_command("EHLO mail.example.org")
            .await
            .unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "mail.example.org"));

        let written = String::from_utf8(protocol.writer.get_ref().clone()).unwrap();
        assert!(
            written.contains("mail.example.org"),
            "EHLO response should include the client domain. Got: {}",
            written
        );
    }

    #[tokio::test]
    async fn test_ehlo_advertises_configured_size() {
        use std::io::Cursor;
        let reader = BufReader::new(io::empty());
        let output_buffer = Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, output_buffer, 4242);

        let result = protocol
            .process_command("EHLO mail.example.org")
            .await
            .unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "mail.example.org"));

        let written = String::from_utf8(protocol.writer.get_ref().clone()).unwrap();
        assert!(
            written.contains("250-SIZE 4242\r\n"),
            "EHLO response should advertise SIZE with the configured max. Got: {}",
            written
        );
    }

    #[tokio::test]
    async fn test_ehlo_no_domain_uses_client_fallback() {
        use std::io::Cursor;
        let reader = BufReader::new(io::empty());
        let output_buffer = Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, output_buffer, 26_214_400);

        let result = protocol.process_command("EHLO").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Helo(ref d) if d == "client"));

        let written = String::from_utf8(protocol.writer.get_ref().clone()).unwrap();
        assert!(
            written.contains("client"),
            "EHLO without domain should use 'client' fallback. Got: {}",
            written
        );
    }

    // --- Additional edge cases ---

    #[tokio::test]
    async fn test_additional_rcpt_to_in_rcptto_state() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::RcptTo;
        let result = protocol
            .process_command("RCPT TO:<another@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "another@example.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);
    }

    #[tokio::test]
    async fn test_mail_from_bad_syntax() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::Greeted;
        let result = protocol.process_command("MAIL FROM:").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
    }

    #[tokio::test]
    async fn test_rcpt_to_bad_syntax_in_mailfrom() {
        let mut protocol = create_test_protocol();
        protocol.state = SmtpState::MailFrom;
        let result = protocol.process_command("RCPT TO:").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
    }

    #[tokio::test]
    async fn test_send_greeting_output() {
        use std::io::Cursor;
        let reader = BufReader::new(io::empty());
        let output_buffer = Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, output_buffer, 26_214_400);

        protocol.send_greeting().await.unwrap();

        let written = String::from_utf8(protocol.writer.get_ref().clone()).unwrap();
        assert!(written.starts_with("220"));
        assert!(written.contains("MailLaser"));
        assert!(written.ends_with("\r\n"));
    }

    // --- ESMTP parameters on MAIL FROM / RCPT TO (RFC 5321 §4.1.2, RFC 1870) ---

    type CapturingProtocol = SmtpProtocol<BufReader<io::Empty>, std::io::Cursor<Vec<u8>>>;

    // Protocol whose writer captures every reply, so tests can assert exact response lines.
    fn create_capturing_protocol(
        max_message_size_bytes: u64,
        state: SmtpState,
    ) -> CapturingProtocol {
        let reader = BufReader::new(io::empty());
        let writer = std::io::Cursor::new(Vec::new());
        let mut protocol = SmtpProtocol::new(reader, writer, max_message_size_bytes);
        protocol.state = state;
        protocol
    }

    fn written(protocol: &CapturingProtocol) -> String {
        String::from_utf8(protocol.writer.get_ref().clone()).unwrap()
    }

    const SIZE_EXCEEDED_REPLY: &str =
        "552 5.3.4 Message size exceeds fixed maximum message size\r\n";
    const MAIL_FROM_SYNTAX_REPLY: &str = "501 Syntax error in MAIL FROM parameters\r\n";

    // The exact command Google Workspace sends after seeing `250-SIZE` in our EHLO reply.
    #[tokio::test]
    async fn test_mail_from_with_size_param_is_accepted() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<luisv@languagers.com> SIZE=68311")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "luisv@languagers.com"),
            "Expected MailFrom(luisv@languagers.com), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
        // No reply here: the session loop writes the 250 after recording the sender.
        assert_eq!(written(&protocol), "");
    }

    #[tokio::test]
    async fn test_lowercase_mail_from_with_lowercase_size_param() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("mail from:<a@b.com> size=83")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "a@b.com"),
            "Expected MailFrom(a@b.com), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
    }

    #[tokio::test]
    async fn test_mail_from_size_exceeding_max_returns_552() {
        let mut protocol = create_capturing_protocol(1024, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<a@b.com> SIZE=99999999")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::Continue),
            "Expected Continue after 552, got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
        assert_eq!(written(&protocol), SIZE_EXCEEDED_REPLY);
    }

    #[tokio::test]
    async fn test_mail_from_size_equal_to_max_is_accepted() {
        let mut protocol = create_capturing_protocol(1024, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<a@b.com> SIZE=1024")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "a@b.com"),
            "SIZE equal to the limit must be accepted, got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
        assert_eq!(written(&protocol), "");
    }

    #[tokio::test]
    async fn test_mail_from_non_numeric_size_returns_501() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<a@b.com> SIZE=abc")
            .await
            .unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);
        assert_eq!(written(&protocol), MAIL_FROM_SYNTAX_REPLY);
    }

    #[tokio::test]
    async fn test_mail_from_size_without_value_returns_501() {
        for line in [
            "MAIL FROM:<a@b.com> SIZE=",
            "MAIL FROM:<a@b.com> SIZE",
            "MAIL FROM:<a@b.com> SIZE=-5",
        ] {
            let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
            let result = protocol.process_command(line).await.unwrap();
            assert!(
                matches!(result, SmtpCommandResult::Continue),
                "{:?} should be rejected, got {:?}",
                line,
                result
            );
            assert_eq!(protocol.get_state(), SmtpState::Greeted, "line: {:?}", line);
            assert_eq!(
                written(&protocol),
                MAIL_FROM_SYNTAX_REPLY,
                "line: {:?}",
                line
            );
        }
    }

    #[tokio::test]
    async fn test_mail_from_ignores_unknown_params() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<a@b.com> BODY=8BITMIME SIZE=10")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "a@b.com"),
            "Expected MailFrom(a@b.com), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
    }

    // `AUTH=<>` carries angle brackets of its own; they must not be mistaken for the path.
    #[tokio::test]
    async fn test_mail_from_ignores_auth_param_with_brackets() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<a@b.com> AUTH=<> SIZE=10")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "a@b.com"),
            "Expected MailFrom(a@b.com), got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_mail_from_display_name_path_with_params() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<John Doe <john@example.com>> SIZE=10")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "john@example.com"),
            "Expected MailFrom(john@example.com), got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_mail_from_unbracketed_path_with_params() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:user@example.com SIZE=10")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "user@example.com"),
            "Expected MailFrom(user@example.com), got {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_plain_mail_from_without_params_still_accepted() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::Greeted);
        let result = protocol
            .process_command("MAIL FROM:<user@example.com>")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "user@example.com"),
            "Expected MailFrom(user@example.com), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);
        assert_eq!(written(&protocol), "");
    }

    #[tokio::test]
    async fn test_rcpt_to_with_notify_param_is_accepted() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::MailFrom);
        let result = protocol
            .process_command("RCPT TO:<translate@meridian.govcraft.ai> NOTIFY=NEVER")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "translate@meridian.govcraft.ai"),
            "Expected RcptTo(translate@meridian.govcraft.ai), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);
        // The session loop decides between 250 and 550; nothing is written here.
        assert_eq!(written(&protocol), "");
    }

    #[tokio::test]
    async fn test_additional_rcpt_to_with_params_in_rcptto_state() {
        let mut protocol = create_capturing_protocol(26_214_400, SmtpState::RcptTo);
        let result = protocol
            .process_command(
                "rcpt to:<another@example.com> NOTIFY=SUCCESS,FAILURE ORCPT=rfc822;another@example.com",
            )
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "another@example.com"),
            "Expected RcptTo(another@example.com), got {:?}",
            result
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);
    }

    // SIZE is a MAIL FROM parameter; on RCPT TO it is just another ignored parameter.
    #[tokio::test]
    async fn test_rcpt_to_does_not_validate_size_param() {
        let mut protocol = create_capturing_protocol(1024, SmtpState::MailFrom);
        let result = protocol
            .process_command("RCPT TO:<rcpt@example.com> SIZE=abc")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "rcpt@example.com"),
            "Expected RcptTo(rcpt@example.com), got {:?}",
            result
        );
    }

    // Walks a Gmail-style ESMTP session: an oversize declaration is refused with 552
    // without losing the greeting, then the retried transaction runs to end-of-data.
    #[tokio::test]
    async fn test_full_esmtp_transaction_with_parameters() {
        let mut protocol = create_capturing_protocol(100_000, SmtpState::Initial);

        let result = protocol
            .process_command("EHLO mail-yw1-f169.google.com")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::Helo(ref d) if d == "mail-yw1-f169.google.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let result = protocol
            .process_command("MAIL FROM:<luisv@languagers.com> SIZE=200000")
            .await
            .unwrap();
        assert!(matches!(result, SmtpCommandResult::Continue));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let result = protocol
            .process_command("MAIL FROM:<luisv@languagers.com> SIZE=68311 BODY=8BITMIME")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::MailFrom(ref email) if email == "luisv@languagers.com")
        );
        assert_eq!(protocol.get_state(), SmtpState::MailFrom);

        let result = protocol
            .process_command("RCPT TO:<translate@meridian.govcraft.ai> NOTIFY=NEVER")
            .await
            .unwrap();
        assert!(
            matches!(result, SmtpCommandResult::RcptTo(ref email) if email == "translate@meridian.govcraft.ai")
        );
        assert_eq!(protocol.get_state(), SmtpState::RcptTo);

        let result = protocol.process_command("DATA").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataStart));

        let result = protocol.process_command("Subject: Test").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataLine(ref line) if line == "Subject: Test"));

        let result = protocol.process_command(".").await.unwrap();
        assert!(matches!(result, SmtpCommandResult::DataEnd));
        assert_eq!(protocol.get_state(), SmtpState::Greeted);

        let output = written(&protocol);
        assert!(output.contains("250-SIZE 100000\r\n"), "Got: {}", output);
        assert!(output.contains(SIZE_EXCEEDED_REPLY), "Got: {}", output);
        assert!(output.contains("354 "), "Got: {}", output);
        assert!(
            !output.contains("501"),
            "No command may be rejected as a syntax error. Got: {}",
            output
        );
    }

    // --- Pure helpers: path / parameter splitting and SIZE checks ---

    #[test]
    fn test_split_path_and_params_bracketed_paths() {
        let cases = [
            ("<a@b.com>", ("<a@b.com>", "")),
            ("<a@b.com> SIZE=10", ("<a@b.com>", "SIZE=10")),
            (
                "  <a@b.com>   SIZE=10  BODY=8BITMIME ",
                ("<a@b.com>", "SIZE=10  BODY=8BITMIME"),
            ),
            ("<a@b.com> AUTH=<>", ("<a@b.com>", "AUTH=<>")),
            (
                "<John Doe <john@example.com>> SIZE=10",
                ("<John Doe <john@example.com>>", "SIZE=10"),
            ),
            (
                "<\"odd>local\"@example.com> SIZE=10",
                ("<\"odd>local\"@example.com>", "SIZE=10"),
            ),
            (
                "<\"esc\\\"aped>\"@example.com> SIZE=10",
                ("<\"esc\\\"aped>\"@example.com>", "SIZE=10"),
            ),
        ];
        for (argument, expected) in cases {
            assert_eq!(
                split_path_and_params(argument),
                expected,
                "argument: {:?}",
                argument
            );
        }
    }

    #[test]
    fn test_split_path_and_params_unbracketed_and_unterminated() {
        let cases = [
            ("user@example.com", ("user@example.com", "")),
            ("user@example.com SIZE=10", ("user@example.com", "SIZE=10")),
            // Unterminated path: returned whole so the address parser rejects it.
            ("<a@b.com SIZE=10", ("<a@b.com SIZE=10", "")),
            ("", ("", "")),
        ];
        for (argument, expected) in cases {
            assert_eq!(
                split_path_and_params(argument),
                expected,
                "argument: {:?}",
                argument
            );
        }
    }

    #[test]
    fn test_split_envelope_argument_uses_text_after_first_colon() {
        assert_eq!(
            split_envelope_argument("MAIL FROM: <a@b.com> SIZE=10"),
            Some(("<a@b.com>", "SIZE=10"))
        );
        assert_eq!(split_envelope_argument("MAIL FROM"), None);
    }

    #[test]
    fn test_esmtp_params_split_keyword_and_value() {
        let params: Vec<EsmtpParam<'_>> = esmtp_params("BODY=8BITMIME SMTPUTF8 AUTH=<>").collect();
        assert_eq!(
            params,
            vec![
                EsmtpParam {
                    keyword: "BODY",
                    value: Some("8BITMIME"),
                },
                EsmtpParam {
                    keyword: "SMTPUTF8",
                    value: None,
                },
                EsmtpParam {
                    keyword: "AUTH",
                    value: Some("<>"),
                },
            ]
        );
        assert!(params[0].is("body"));
        assert!(!params[0].is("SIZE"));
    }

    #[test]
    fn test_check_size_param_outcomes() {
        let cases = [
            ("", SizeCheck::Acceptable),
            ("BODY=8BITMIME", SizeCheck::Acceptable),
            ("SIZE=0", SizeCheck::Acceptable),
            ("SIZE=100", SizeCheck::Acceptable),
            ("size=101", SizeCheck::Exceeds(101)),
            ("BODY=8BITMIME Size=500", SizeCheck::Exceeds(500)),
            ("SIZE=abc", SizeCheck::Malformed),
            ("SIZE=", SizeCheck::Malformed),
            ("SIZE", SizeCheck::Malformed),
            ("SIZE=-5", SizeCheck::Malformed),
            ("SIZE=+5", SizeCheck::Malformed),
            ("SIZE=1e3", SizeCheck::Malformed),
        ];
        for (params, expected) in cases {
            assert_eq!(
                check_size_param(params, 100),
                expected,
                "params: {:?}",
                params
            );
        }
    }

    #[test]
    fn test_check_size_param_overflow_saturates_and_exceeds() {
        assert_eq!(
            check_size_param("SIZE=99999999999999999999999", u64::MAX - 1),
            SizeCheck::Exceeds(u64::MAX)
        );
    }
}
