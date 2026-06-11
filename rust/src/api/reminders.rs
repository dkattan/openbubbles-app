use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::prelude::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

const REMINDER_STORES_RELATIVE_PATH: &str =
    "Library/Group Containers/group.com.apple.reminders/Container_v1/Stores";
const REMINDERS_APP_CREATE_SCRIPT: &str = r#"
function run(argv) {
  const [title, body, listName, dueDateMs, remindMeDateMs] = argv;
  const reminders = Application("Reminders");
  reminders.includeStandardAdditions = true;
  reminders.activate();

  const list = listName ? reminders.lists.byName(listName) : reminders.defaultList();
  if (listName && !list.exists()) {
    throw new Error(`Reminders list not found: ${listName}`);
  }

  const properties = { name: title };
  if (body) properties.body = body;
  if (dueDateMs) properties.dueDate = new Date(Number(dueDateMs));
  if (remindMeDateMs) properties.remindMeDate = new Date(Number(remindMeDateMs));

  const reminder = reminders.Reminder(properties);
  list.reminders.push(reminder);
  reminders.show(reminder);

  return JSON.stringify({
    reminder_id: reminder.id(),
    list_name: list.name(),
  });
}
"#;
const REMINDERS_APP_DISMISS_DETAILS_SCRIPT: &str = r#"
tell application "System Events"
  tell process "Reminders"
    set frontmost to true
    key code 53
    delay 0.3
  end tell
end tell
"#;
const REMINDERS_APP_MARK_URGENT_SCRIPT: &str = r#"
tell application "System Events"
  tell process "Reminders"
    set frontmost to true
    tell menu bar 1
      tell menu bar item "Edit"
        click
        delay 0.5
        click menu item "Mark as Urgent" of menu 1
      end tell
    end tell
  end tell
end tell
"#;
const REMINDERS_APP_SELECT_ROW_SWIFT: &str = r#"
import AppKit
import ApplicationServices

func attr<T>(_ el: AXUIElement, _ name: String) -> T? {
    var value: CFTypeRef?
    let err = AXUIElementCopyAttributeValue(el, name as CFString, &value)
    guard err == .success, let v = value else { return nil }
    return (v as AnyObject) as? T
}

func allChildren(_ el: AXUIElement) -> [AXUIElement] {
    (attr(el, kAXChildrenAttribute) as [AXUIElement]?) ?? []
}

func text(_ el: AXUIElement) -> String {
    let parts = [
        attr(el, kAXDescriptionAttribute) as String?,
        attr(el, kAXTitleAttribute) as String?,
        attr(el, kAXValueAttribute) as String?
    ]
    return parts.compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " | ")
}

func deepText(_ el: AXUIElement) -> String {
    var parts: [String] = []
    let here = text(el)
    if !here.isEmpty {
        parts.append(here)
    }
    for child in allChildren(el) {
        parts.append(deepText(child))
    }
    return parts.filter { !$0.isEmpty }.joined(separator: " || ")
}

func rows(in el: AXUIElement) -> [AXUIElement] {
    var out: [AXUIElement] = []
    let role: String = attr(el, kAXRoleAttribute) ?? ""
    if role == kAXOutlineRole as String {
        out += (attr(el, kAXRowsAttribute) as [AXUIElement]?) ?? []
    }
    for child in allChildren(el) {
        out += rows(in: child)
    }
    return out
}

func frame(of el: AXUIElement) -> CGRect? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(el, "AXFrame" as CFString, &value) == .success,
          let axv = value,
          CFGetTypeID(axv) == AXValueGetTypeID()
    else {
        return nil
    }
    let axValue = axv as! AXValue
    var rect = CGRect.zero
    guard AXValueGetValue(axValue, .cgRect, &rect) else {
        return nil
    }
    return rect
}

func click(at point: CGPoint) {
    let src = CGEventSource(stateID: .hidSystemState)
    let move = CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left)
    let down = CGEvent(mouseEventSource: src, mouseType: .leftMouseDown, mouseCursorPosition: point, mouseButton: .left)
    let up = CGEvent(mouseEventSource: src, mouseType: .leftMouseUp, mouseCursorPosition: point, mouseButton: .left)
    move?.post(tap: .cghidEventTap)
    down?.post(tap: .cghidEventTap)
    up?.post(tap: .cghidEventTap)
}

guard AXIsProcessTrusted() else {
    fputs("AX not trusted\n", stderr)
    exit(2)
}

let tokens = [
    ProcessInfo.processInfo.environment["ROW_MATCH"],
    ProcessInfo.processInfo.environment["ROW_MATCH_2"]
]
    .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
    .filter { !$0.isEmpty }

guard !tokens.isEmpty else {
    fputs("ROW_MATCH missing\n", stderr)
    exit(3)
}

guard let app = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.reminders").first else {
    fputs("Reminders not running\n", stderr)
    exit(4)
}

app.activate()
usleep(800_000)

let axApp = AXUIElementCreateApplication(app.processIdentifier)
guard let win = (attr(axApp, kAXWindowsAttribute) as [AXUIElement]?)?.first else {
    fputs("No window\n", stderr)
    exit(5)
}

let matches = rows(in: win).compactMap { row -> (AXUIElement, String)? in
    let description = deepText(row)
    return tokens.allSatisfy { description.contains($0) } ? (row, description) : nil
}

if matches.isEmpty {
    fputs("No matching row\n", stderr)
    exit(6)
}

if matches.count > 1 {
    fputs("Multiple matching rows\n", stderr)
    for (_, description) in matches {
        fputs(description + "\n", stderr)
    }
    exit(7)
}

let (row, description) = matches[0]
guard let rect = frame(of: row) else {
    fputs("Matched row had no frame\n", stderr)
    exit(8)
}

let point = CGPoint(x: rect.midX, y: rect.midY)
print("clicking point=\(point) text=\(description)")
click(at: point)
usleep(800_000)
"#;
const REMINDER_UI_POLL_INTERVAL: Duration = Duration::from_millis(300);
const REMINDER_UI_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalReminderUrgentAccount {
    #[serde(rename = "isEnabled")]
    pub is_enabled: bool,
    #[serde(rename = "personID")]
    pub person_id: String,
    #[serde(rename = "modifiedOn")]
    pub modified_on: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalReminderUrgentState {
    #[serde(default)]
    pub account: Vec<LocalReminderUrgentAccount>,
    #[serde(rename = "minimumSupportedVersion")]
    pub minimum_supported_version: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalReminderSnapshot {
    pub title: Option<String>,
    pub ck_identifier: Option<String>,
    pub local_identifier_hex: Option<String>,
    pub list_name: Option<String>,
    pub due_date: Option<f64>,
    pub is_urgent_state_enabled_for_current_user: Option<bool>,
    pub urgent_alarm: Option<LocalReminderUrgentState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalReminderStoreSnapshot {
    pub store_file: String,
    pub account_name: Option<String>,
    pub account_person_id: Option<String>,
    pub account_person_id_salt_base64: Option<String>,
    pub account_ck_user_record_name: Option<String>,
    pub account_ck_identifier: Option<String>,
    pub replica_manager_identifiers: Vec<String>,
    pub reminders: Vec<LocalReminderSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemindersAppReminderRequest {
    pub title: String,
    pub body: Option<String>,
    pub list_name: Option<String>,
    pub due_date_unix_seconds: Option<f64>,
    pub remind_me_date_unix_seconds: Option<f64>,
    pub mark_urgent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemindersAppReminderResult {
    pub reminder_id: String,
    pub ck_identifier: String,
    pub store_file: String,
    pub title: Option<String>,
    pub list_name: Option<String>,
    pub due_date: Option<f64>,
    pub is_urgent_state_enabled_for_current_user: Option<bool>,
    pub urgent_alarm: Option<LocalReminderUrgentState>,
}

#[derive(Debug, Deserialize)]
struct CreatedReminderScriptResult {
    reminder_id: String,
    list_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct StoreReminderMatch {
    store_file: String,
    reminder: LocalReminderSnapshot,
}

pub fn scan_local_reminder_stores() -> Result<Vec<LocalReminderStoreSnapshot>> {
    let home = env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    scan_local_reminder_stores_in(&PathBuf::from(home).join(REMINDER_STORES_RELATIVE_PATH))
}

pub fn create_reminder_via_reminders_app(
    request: RemindersAppReminderRequest,
) -> Result<RemindersAppReminderResult> {
    ensure!(
        cfg!(target_os = "macos"),
        "Reminders app automation is only supported on macOS"
    );

    let title = request.title.trim();
    ensure!(!title.is_empty(), "reminder title must not be empty");

    let body = request
        .body
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let list_name = request
        .list_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let created_output = run_osascript(
        "JavaScript",
        REMINDERS_APP_CREATE_SCRIPT,
        &[
            title.to_string(),
            body.unwrap_or_default().to_string(),
            list_name.unwrap_or_default().to_string(),
            optional_unix_seconds_to_millis(request.due_date_unix_seconds)?,
            optional_unix_seconds_to_millis(request.remind_me_date_unix_seconds)?,
        ],
    )?;
    let created: CreatedReminderScriptResult = serde_json::from_str(created_output.trim())
        .with_context(|| {
            format!(
                "failed to decode Reminders create result: {}",
                created_output.trim()
            )
        })?;
    let ck_identifier = parse_reminder_identifier(&created.reminder_id)?;

    if request.mark_urgent {
        select_reminder_row(title, body)?;
        dismiss_reminder_details_popover()?;
        mark_selected_reminder_urgent()?;
    }

    let matched = wait_for_reminder_snapshot(&ck_identifier, request.mark_urgent)?;
    Ok(RemindersAppReminderResult {
        reminder_id: created.reminder_id,
        ck_identifier,
        store_file: matched.store_file,
        title: matched.reminder.title,
        list_name: matched
            .reminder
            .list_name
            .or(created.list_name)
            .or_else(|| list_name.map(ToOwned::to_owned)),
        due_date: matched.reminder.due_date,
        is_urgent_state_enabled_for_current_user: matched
            .reminder
            .is_urgent_state_enabled_for_current_user,
        urgent_alarm: matched.reminder.urgent_alarm,
    })
}

pub(crate) fn scan_local_reminder_stores_in(
    store_dir: &Path,
) -> Result<Vec<LocalReminderStoreSnapshot>> {
    let mut store_paths = fs::read_dir(store_dir)
        .with_context(|| {
            format!(
                "failed to read Reminder stores directory {}",
                store_dir.display()
            )
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "sqlite")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("Data"))
        })
        .collect::<Vec<_>>();
    store_paths.sort();

    store_paths
        .into_iter()
        .map(|path| read_store_snapshot(&path))
        .collect()
}

fn read_store_snapshot(path: &Path) -> Result<LocalReminderStoreSnapshot> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open Reminder store {}", path.display()))?;

    let account = conn
        .query_row(
            "SELECT ZNAME, ZPERSONID, ZCKUSERRECORDNAME, ZCKIDENTIFIER, ZPERSONIDSALT_V1
             FROM ZREMCDOBJECT
             WHERE ZNAME = 'iCloud'
             LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                ))
            },
        )
        .optional()
        .with_context(|| format!("failed reading account row from {}", path.display()))?;

    let mut replica_stmt = conn
        .prepare(
            "SELECT ZIDENTIFIER
             FROM ZREMCDREPLICAMANAGER
             WHERE ZIDENTIFIER IS NOT NULL
             ORDER BY Z_PK",
        )
        .with_context(|| {
            format!(
                "failed preparing replica manager query for {}",
                path.display()
            )
        })?;
    let replica_manager_identifiers = replica_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .with_context(|| {
            format!(
                "failed reading replica manager rows from {}",
                path.display()
            )
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .with_context(|| {
            format!(
                "failed collecting replica manager rows from {}",
                path.display()
            )
        })?;

    let has_urgent_flag = has_table_column(
        &conn,
        "ZREMCDREMINDER",
        "ZISURGENTSTATEENABLEDFORCURRENTUSER",
    )?;
    let urgent_flag_column = if has_urgent_flag {
        "r.ZISURGENTSTATEENABLEDFORCURRENTUSER"
    } else {
        "NULL"
    };

    let mut reminder_stmt = conn
        .prepare(&format!(
            "SELECT
                r.ZTITLE,
                r.ZCKIDENTIFIER,
                hex(r.ZIDENTIFIER),
                l.ZNAME,
                r.ZDUEDATE,
                {urgent_flag_column},
                r.ZURGENTPRESENTATIONALARMSASDATA
             FROM ZREMCDREMINDER r
             LEFT JOIN ZREMCDBASELIST l ON l.Z_PK = r.ZLIST
             ORDER BY r.Z_PK"
        ))
        .with_context(|| format!("failed preparing reminder query for {}", path.display()))?;

    let reminders = reminder_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<f64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ))
        })
        .with_context(|| format!("failed reading reminders from {}", path.display()))?
        .map(|row| {
            let (
                title,
                ck_identifier,
                local_identifier_hex,
                list_name,
                due_date,
                urgent_enabled,
                urgent_alarm_blob,
            ) = row?;

            let urgent_alarm = urgent_alarm_blob
                .filter(|blob| !blob.is_empty())
                .map(|blob| {
                    serde_json::from_slice::<LocalReminderUrgentState>(&blob).with_context(|| {
                        format!(
                            "failed to decode urgent reminder JSON from {}",
                            path.display()
                        )
                    })
                })
                .transpose()?;

            Ok(LocalReminderSnapshot {
                title,
                ck_identifier: normalize_string(ck_identifier),
                local_identifier_hex: normalize_string(local_identifier_hex),
                list_name: normalize_string(list_name),
                due_date,
                is_urgent_state_enabled_for_current_user: urgent_enabled.map(|value| value != 0),
                urgent_alarm,
            })
        })
        .collect::<Result<Vec<_>, anyhow::Error>>()?;

    let (
        account_name,
        account_person_id,
        account_ck_user_record_name,
        account_ck_identifier,
        account_person_id_salt_base64,
    ) = if let Some((name, person_id, user_record_name, ck_identifier, person_id_salt)) = account {
        (
            normalize_string(name),
            normalize_string(person_id),
            normalize_string(user_record_name),
            normalize_string(ck_identifier),
            person_id_salt.map(|salt| BASE64_STANDARD.encode(salt)),
        )
    } else {
        (None, None, None, None, None)
    };

    Ok(LocalReminderStoreSnapshot {
        store_file: path.display().to_string(),
        account_name,
        account_person_id,
        account_person_id_salt_base64,
        account_ck_user_record_name,
        account_ck_identifier,
        replica_manager_identifiers,
        reminders,
    })
}

fn has_table_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("failed to inspect schema for {table}"))?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .with_context(|| format!("failed to read schema rows for {table}"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .with_context(|| format!("failed to collect schema rows for {table}"))?;

    Ok(columns.iter().any(|candidate| candidate == column))
}

fn normalize_string(value: Option<String>) -> Option<String> {
    value.and_then(|value| if value.is_empty() { None } else { Some(value) })
}

fn optional_unix_seconds_to_millis(value: Option<f64>) -> Result<String> {
    value
        .map(|value| {
            ensure!(
                value.is_finite(),
                "reminder timestamps must be finite UNIX seconds"
            );
            Ok(((value * 1000.0).round() as i64).to_string())
        })
        .transpose()
        .map(|value| value.unwrap_or_default())
}

fn parse_reminder_identifier(reminder_id: &str) -> Result<String> {
    let trimmed = reminder_id.trim();
    ensure!(
        !trimmed.is_empty(),
        "Reminders returned an empty reminder identifier"
    );
    Ok(trimmed
        .trim_start_matches("x-apple-reminder://")
        .trim_start_matches("x-apple-reminderkit://REMCDReminder/")
        .to_string())
}

fn wait_for_reminder_snapshot(
    ck_identifier: &str,
    urgent_required: bool,
) -> Result<StoreReminderMatch> {
    let store_dir = reminder_store_dir()?;
    let deadline = Instant::now() + REMINDER_UI_TIMEOUT;
    let mut last_seen: Option<StoreReminderMatch> = None;

    loop {
        if let Some(found) = find_reminder_by_ck_identifier(&store_dir, ck_identifier)? {
            if !urgent_required
                || found.reminder.is_urgent_state_enabled_for_current_user == Some(true)
            {
                return Ok(found);
            }
            last_seen = Some(found);
        }

        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(REMINDER_UI_POLL_INTERVAL);
    }

    if let Some(found) = last_seen {
        bail!(
            "reminder {} was created in {}, but urgent state never persisted (latest urgent flag: {:?})",
            ck_identifier,
            found.store_file,
            found.reminder.is_urgent_state_enabled_for_current_user
        );
    }

    bail!(
        "reminder {} did not appear in the local Reminder stores before timing out",
        ck_identifier
    )
}

fn find_reminder_by_ck_identifier(
    store_dir: &Path,
    ck_identifier: &str,
) -> Result<Option<StoreReminderMatch>> {
    for store in scan_local_reminder_stores_in(store_dir)? {
        if let Some(reminder) = store
            .reminders
            .into_iter()
            .find(|reminder| reminder.ck_identifier.as_deref() == Some(ck_identifier))
        {
            return Ok(Some(StoreReminderMatch {
                store_file: store.store_file,
                reminder,
            }));
        }
    }

    Ok(None)
}

fn reminder_store_dir() -> Result<PathBuf> {
    let home = env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join(REMINDER_STORES_RELATIVE_PATH))
}

fn select_reminder_row(title: &str, body: Option<&str>) -> Result<()> {
    let mut command = Command::new("swift");
    command
        .arg("-")
        .env("ROW_MATCH", title)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(body) = body {
        command.env("ROW_MATCH_2", body);
    }

    let mut child = command
        .spawn()
        .context("failed to launch swift for Reminders row selection")?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow!("swift stdin was unavailable"))?
        .write_all(REMINDERS_APP_SELECT_ROW_SWIFT.as_bytes())
        .context("failed writing Reminders AX selector script to swift stdin")?;
    let output = child
        .wait_with_output()
        .context("failed waiting for Reminders AX selector to finish")?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let code = output.status.code();
    match code {
        Some(2) => bail!(
            "Accessibility access is required to select the reminder row before marking it urgent"
        ),
        Some(6) => bail!("failed to find the newly-created reminder row in Reminders"),
        Some(7) => bail!(
            "multiple reminder rows matched the new reminder title/body; use a more specific title or body"
        ),
        _ => bail!(
            "failed to select the new reminder row in Reminders{}{}",
            if code.is_some() { " (swift helper failed)" } else { "" },
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            }
        ),
    }
}

fn dismiss_reminder_details_popover() -> Result<()> {
    run_osascript("AppleScript", REMINDERS_APP_DISMISS_DETAILS_SCRIPT, &[]).map(|_| ())
}

fn mark_selected_reminder_urgent() -> Result<()> {
    run_osascript("AppleScript", REMINDERS_APP_MARK_URGENT_SCRIPT, &[]).map(|_| ())
}

fn run_osascript(language: &str, script: &str, args: &[String]) -> Result<String> {
    let mut command = Command::new("osascript");
    if language != "AppleScript" {
        command.arg("-l").arg(language);
    }
    command
        .arg("-")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to launch osascript for {language}"))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow!("osascript stdin was unavailable"))?
        .write_all(script.as_bytes())
        .with_context(|| format!("failed writing {language} to osascript stdin"))?;
    let output = child
        .wait_with_output()
        .with_context(|| format!("failed waiting for osascript {language} run to finish"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        bail!(
            "osascript {language} failed{}",
            if !stderr.is_empty() {
                format!(": {stderr}")
            } else if !stdout.is_empty() {
                format!(": {stdout}")
            } else {
                String::new()
            }
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use rusqlite::Connection;
    use uuid::Uuid;

    use super::{
        find_reminder_by_ck_identifier, parse_reminder_identifier, scan_local_reminder_stores_in,
        LocalReminderUrgentState,
    };

    #[test]
    fn scans_cloud_backed_urgent_reminder_store() {
        let test_dir =
            std::env::temp_dir().join(format!("openbubbles-reminders-{}", Uuid::new_v4()));
        fs::create_dir_all(&test_dir).unwrap();

        let db_path = test_dir.join("Data-test.sqlite");
        seed_store(&db_path, true);

        let stores = scan_local_reminder_stores_in(&test_dir).unwrap();
        assert_eq!(stores.len(), 1);

        let store = &stores[0];
        assert_eq!(store.account_person_id.as_deref(), Some("person-id"));
        assert_eq!(
            store.account_person_id_salt_base64.as_deref(),
            Some("AQIDBA==")
        );
        assert_eq!(
            store.replica_manager_identifiers,
            vec!["store-id/com.apple.reminders".to_string()]
        );
        assert_eq!(store.reminders.len(), 1);

        let reminder = &store.reminders[0];
        assert_eq!(reminder.title.as_deref(), Some("Test reminder"));
        assert_eq!(
            reminder.ck_identifier.as_deref(),
            Some("A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C")
        );
        assert_eq!(
            reminder.local_identifier_hex.as_deref(),
            Some("A0EB8DE04A654A5DA7F45B1BDF33564C")
        );
        assert_eq!(
            reminder.is_urgent_state_enabled_for_current_user,
            Some(true)
        );
        assert_eq!(reminder.list_name.as_deref(), Some("Reminders"));

        let urgent_alarm = reminder.urgent_alarm.as_ref().unwrap();
        assert_eq!(
            urgent_alarm,
            &LocalReminderUrgentState {
                account: vec![super::LocalReminderUrgentAccount {
                    is_enabled: true,
                    person_id: "person-id".to_string(),
                    modified_on: Some(802259514.046512),
                }],
                minimum_supported_version: Some(20251103),
            }
        );

        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn treats_missing_urgent_flag_column_as_unknown() {
        let test_dir =
            std::env::temp_dir().join(format!("openbubbles-reminders-{}", Uuid::new_v4()));
        fs::create_dir_all(&test_dir).unwrap();

        let db_path = test_dir.join("Data-test.sqlite");
        seed_store(&db_path, false);

        let stores = scan_local_reminder_stores_in(&test_dir).unwrap();
        assert_eq!(
            stores[0].reminders[0].is_urgent_state_enabled_for_current_user,
            None
        );

        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn parses_reminder_deep_links_into_ck_identifiers() {
        assert_eq!(
            parse_reminder_identifier("x-apple-reminder://A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C")
                .unwrap(),
            "A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C"
        );
        assert_eq!(
            parse_reminder_identifier("A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C").unwrap(),
            "A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C"
        );
    }

    #[test]
    fn finds_reminders_by_ck_identifier_across_store_snapshots() {
        let test_dir =
            std::env::temp_dir().join(format!("openbubbles-reminders-{}", Uuid::new_v4()));
        fs::create_dir_all(&test_dir).unwrap();

        let db_path = test_dir.join("Data-test.sqlite");
        seed_store(&db_path, true);

        let found =
            find_reminder_by_ck_identifier(&test_dir, "A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C")
                .unwrap()
                .unwrap();
        assert_eq!(found.store_file, db_path.display().to_string());
        assert_eq!(found.reminder.title.as_deref(), Some("Test reminder"));

        let _ = fs::remove_dir_all(&test_dir);
    }

    fn seed_store(path: &Path, include_urgent_flag: bool) {
        let conn = Connection::open(path).unwrap();
        let urgent_flag_column = if include_urgent_flag {
            "ZISURGENTSTATEENABLEDFORCURRENTUSER INTEGER,"
        } else {
            ""
        };
        conn.execute_batch(&format!(
            "
            CREATE TABLE ZREMCDOBJECT (
                ZNAME TEXT,
                ZPERSONID TEXT,
                ZCKUSERRECORDNAME TEXT,
                ZCKIDENTIFIER TEXT,
                ZPERSONIDSALT_V1 BLOB
            );
            CREATE TABLE ZREMCDBASELIST (
                Z_PK INTEGER PRIMARY KEY,
                ZNAME TEXT
            );
            CREATE TABLE ZREMCDREPLICAMANAGER (
                Z_PK INTEGER PRIMARY KEY,
                ZIDENTIFIER TEXT
            );
            CREATE TABLE ZREMCDREMINDER (
                Z_PK INTEGER PRIMARY KEY,
                ZTITLE TEXT,
                ZCKIDENTIFIER TEXT,
                ZIDENTIFIER BLOB,
                ZLIST INTEGER,
                ZDUEDATE REAL,
                {urgent_flag_column}
                ZURGENTPRESENTATIONALARMSASDATA BLOB
            );
            "
        ))
        .unwrap();

        conn.execute(
            "INSERT INTO ZREMCDOBJECT (ZNAME, ZPERSONID, ZCKUSERRECORDNAME, ZCKIDENTIFIER, ZPERSONIDSALT_V1)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                "iCloud",
                "person-id",
                "_user_record",
                "CK-IDENTIFIER",
                vec![1u8, 2, 3, 4],
            ),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZREMCDBASELIST (Z_PK, ZNAME) VALUES (?1, ?2)",
            (1i64, "Reminders"),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZREMCDREPLICAMANAGER (Z_PK, ZIDENTIFIER) VALUES (?1, ?2)",
            (1i64, "store-id/com.apple.reminders"),
        )
        .unwrap();

        let urgent_blob = serde_json::json!({
            "account": [{
                "isEnabled": true,
                "personID": "person-id",
                "modifiedOn": 802259514.046512
            }],
            "minimumSupportedVersion": 20251103
        })
        .to_string()
        .into_bytes();

        if include_urgent_flag {
            conn.execute(
                "INSERT INTO ZREMCDREMINDER (
                    Z_PK,
                    ZTITLE,
                    ZCKIDENTIFIER,
                    ZIDENTIFIER,
                    ZLIST,
                    ZDUEDATE,
                    ZISURGENTSTATEENABLEDFORCURRENTUSER,
                    ZURGENTPRESENTATIONALARMSASDATA
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                (
                    1i64,
                    "Test reminder",
                    "A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C",
                    vec![
                        0xA0, 0xEB, 0x8D, 0xE0, 0x4A, 0x65, 0x4A, 0x5D, 0xA7, 0xF4, 0x5B, 0x1B,
                        0xDF, 0x33, 0x56, 0x4C,
                    ],
                    1i64,
                    802173600f64,
                    1i64,
                    urgent_blob,
                ),
            )
            .unwrap();
        } else {
            conn.execute(
                "INSERT INTO ZREMCDREMINDER (
                    Z_PK,
                    ZTITLE,
                    ZCKIDENTIFIER,
                    ZIDENTIFIER,
                    ZLIST,
                    ZDUEDATE,
                    ZURGENTPRESENTATIONALARMSASDATA
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                (
                    1i64,
                    "Test reminder",
                    "A0EB8DE0-4A65-4A5D-A7F4-5B1BDF33564C",
                    vec![
                        0xA0, 0xEB, 0x8D, 0xE0, 0x4A, 0x65, 0x4A, 0x5D, 0xA7, 0xF4, 0x5B, 0x1B,
                        0xDF, 0x33, 0x56, 0x4C,
                    ],
                    1i64,
                    802173600f64,
                    urgent_blob,
                ),
            )
            .unwrap();
        }
    }
}
