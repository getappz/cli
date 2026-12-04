param([Parameter(Mandatory)][string]$Executable, [switch]$DraftRestore)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This smoke test requires Windows UI Automation.' }
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$clientPath = (Resolve-Path -LiteralPath $Executable).ProviderPath
$profileDir = Join-Path ([IO.Path]::GetTempPath()) ("t3-native-ui-" + [guid]::NewGuid())
$launch = [Diagnostics.ProcessStartInfo]::new($clientPath)
$launch.UseShellExecute = $false
$launch.WorkingDirectory = [IO.Path]::GetDirectoryName($clientPath)
$launch.WindowStyle = 'Hidden'
$launch.ArgumentList.Add('--local')
$launch.Environment['T3_NATIVE_PROFILE_DIR'] = $profileDir
$launch.Environment['PATH'] = [Environment]::SystemDirectory
[void]$launch.Environment.Remove('T3_NATIVE_SESSION_TOKEN')
[void]$launch.Environment.Remove('T3_NATIVE_SERVER_URL')
$client = [Diagnostics.Process]::Start($launch)
function Wait-Control([string]$Name, [switch]$Absent,
    [Windows.Automation.AutomationProperty]$Property = [Windows.Automation.AutomationElement]::NameProperty) {
    $deadline = [datetime]::UtcNow.AddSeconds(120)
    $condition = [Windows.Automation.PropertyCondition]::new($Property, $Name)
    do {
        $client.Refresh()
        if ($client.HasExited) { throw "Native window closed before showing $Name." }
        if ($client.MainWindowHandle -ne [IntPtr]::Zero) {
            try {
                $window = [Windows.Automation.AutomationElement]::FromHandle($client.MainWindowHandle)
                $item = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
                if ($Absent -and $null -eq $item) { return $true }
                if (-not $Absent -and $null -ne $item) { return $item }
            } catch [Windows.Automation.ElementNotAvailableException] { }
        }
        Start-Sleep -Milliseconds 350
    } while ([datetime]::UtcNow -lt $deadline)
    $labels = if ($window) {
        @($window.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition) |
            ForEach-Object { $_.Current.Name } | Where-Object { $_ -and $_ -notmatch '^\.' } | Select-Object -First 12) -join ', '
    }
    throw "The native test window did not reach '$Name' (absent=$Absent). Accessible controls: $labels"
}
function Get-ComposerValue([string]$ExpectedText) {
    # AccessKit exposes the placeholder only while the editor is empty.
    $editor = if ($ExpectedText) {
        Wait-Control $ExpectedText -Property ([Windows.Automation.ValuePattern]::ValueProperty)
    } else {
        Wait-Control 'Message' -Property ([Windows.Automation.AutomationElement]::HelpTextProperty)
    }
    return $editor.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
}
function Close-Client {
    try {
        if (-not $client.HasExited) {
            [void]$client.CloseMainWindow()
            if (-not $client.WaitForExit(20000)) { $client.Kill($true); throw 'Native window did not close.' }
        }
    } finally {
        $client.Dispose()
    }
}
$draftText = "Unsent restart check $([guid]::NewGuid())"
try {
    $add = Wait-Control 'Add project'
    $add.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Folder on the connected server')
    [void](Wait-Control 'Loading folders...' -Absent)
    $cancel = Wait-Control 'Cancel'
    $cancel.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Folder on the connected server' -Absent)
    $settings = Wait-Control 'Settings'
    $settings.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Confirmations')
    $appearance = Wait-Control 'Appearance'
    $action = $null
    if ($appearance.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$action)) {
        $action.Toggle()
    } elseif ($appearance.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$action)) {
        $action.Select()
    } else {
        $appearance.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    }
    [void](Wait-Control 'Color scheme')
    $back = Wait-Control 'Close settings'
    $back.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Add project')
    [void](Wait-Control 'What should we work on?')
    $scratch = Wait-Control 'Start without a project'
    $scratch.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Workspace: Project folder')
    [void](Wait-Control 'No project')
    if ($DraftRestore) {
        $composer = Get-ComposerValue
        $composer.SetValue($draftText)
        $deadline = [datetime]::UtcNow.AddSeconds(10)
        while ($composer.Current.Value -ne $draftText) {
            if ([datetime]::UtcNow -gt $deadline) { throw 'The first-message editor did not receive the draft text.' }
            Start-Sleep -Milliseconds 100
        }
    }
    $cancelDraft = Wait-Control 'Cancel'
    $cancelDraft.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Workspace: Project folder' -Absent)
    [void](Wait-Control 'No project')
} finally {
    Close-Client
}
if ($DraftRestore) {
    $client = [Diagnostics.Process]::Start($launch)
    try {
        [void](Wait-Control 'Add project')
        $newThread = Wait-Control 'New thread'
        $newThread.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
        [void](Wait-Control 'No project')
        [void](Wait-Control 'Workspace: Project folder')
        if ((Get-ComposerValue $draftText).Current.Value -cne $draftText) {
            throw 'A fresh native process did not restore its unsent scratch project prompt.'
        }
    } finally {
        Close-Client
    }
    Write-Output 'PASS: an unsent scratch prompt survived a full native client and managed server restart.'
}

$node = Join-Path ([IO.Path]::GetDirectoryName($clientPath)) 'desktop-runtime/node.exe'
$verifyScratch = @'
import assert from "node:assert/strict";
import { realpathSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

const profile = process.argv[1];
const db = new DatabaseSync(join(profile, "userdata", "statev2.sqlite"), { readOnly: true });
try {
  const projects = db.prepare("SELECT title, workspace_root FROM projection_projects").all();
  assert.equal(projects.length, 1);
  assert.equal(projects[0].title, "No project");
  assert.equal(realpathSync(projects[0].workspace_root), realpathSync(join(profile, "scratch")));
  assert.equal(db.prepare("SELECT count(*) AS total FROM orchestration_v2_projection_threads").get().total, 0);
} finally {
  db.close();
}
'@
& $node --input-type=module -e $verifyScratch $profileDir
if ($LASTEXITCODE -ne 0) { throw 'Scratch persistence check failed.' }
Write-Output 'PASS: packaged local startup with no Node on PATH, project picker, Settings and an unsent draft in the canonical scratch project.'
