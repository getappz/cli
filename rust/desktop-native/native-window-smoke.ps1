param([Parameter(Mandatory)][string]$Executable)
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
function Wait-Control([string]$Name, [switch]$Absent) {
    $deadline = [datetime]::UtcNow.AddSeconds(120)
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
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
    throw "The native window did not reach the expected visibility for '$Name' (absent=$Absent)."
}
try {
    [void](Wait-Control 'Local workspace')
    $add = Wait-Control 'Add project'
    $add.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Folder on the connected server')
    $cancel = Wait-Control 'Cancel'
    $cancel.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Add project')
    $settings = Wait-Control 'Settings'
    $settings.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Appearance on this device')
    $back = Wait-Control 'Back to workspace'
    $back.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Add project')
    [void](Wait-Control 'What should we work on?')
    $scratch = Wait-Control 'Start without a project'
    $scratch.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Workspace: Project folder')
    [void](Wait-Control 'No project')
    $cancelDraft = Wait-Control 'Cancel'
    $cancelDraft.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
    [void](Wait-Control 'Workspace: Project folder' -Absent)
    [void](Wait-Control 'No project')
} finally {
    if (-not $client.HasExited) {
        [void]$client.CloseMainWindow()
        if (-not $client.WaitForExit(20000)) { $client.Kill($true); throw 'Native window did not close.' }
    }
    $client.Dispose()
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
