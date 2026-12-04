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
function Wait-Control([string]$Name) {
    $deadline = [datetime]::UtcNow.AddSeconds(120)
    $condition = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $Name)
    do {
        $client.Refresh()
        if ($client.HasExited) { throw "Native window closed before showing $Name." }
        if ($client.MainWindowHandle -ne [IntPtr]::Zero) {
            try {
                $window = [Windows.Automation.AutomationElement]::FromHandle($client.MainWindowHandle)
                $item = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
                if ($null -ne $item) { return $item }
            } catch [Windows.Automation.ElementNotAvailableException] { }
        }
        Start-Sleep -Milliseconds 350
    } while ([datetime]::UtcNow -lt $deadline)
    throw "The native window did not expose '$Name' to Windows UI Automation."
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
    Write-Output 'PASS: packaged local startup with no Node on PATH, accessible project picker, Settings and return to workspace.'
} finally {
    if (-not $client.HasExited) {
        [void]$client.CloseMainWindow()
        if (-not $client.WaitForExit(20000)) { $client.Kill($true); throw 'Native window did not close.' }
    }
    $client.Dispose()
}
