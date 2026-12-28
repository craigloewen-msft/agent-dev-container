# Installs the latest agent-dev-container release for the current user:
#
#   irm https://raw.githubusercontent.com/craigloewen-msft/agent-dev-container/main/scripts/install.ps1 | iex
#
# Unzips it into %LOCALAPPDATA%\Programs\agent-dev-container (or $env:AGENT_DEV_CONTAINER_INSTALL_DIR)
# and adds that folder to the user's PATH. Run it again to update.
$ErrorActionPreference = 'Stop'

$repo = 'craigloewen-msft/agent-dev-container'
$dir = if ($env:AGENT_DEV_CONTAINER_INSTALL_DIR) { $env:AGENT_DEV_CONTAINER_INSTALL_DIR } else {
    Join-Path $env:LOCALAPPDATA 'Programs\agent-dev-container'
}

if (-not (Get-Command wslc.exe -ErrorAction SilentlyContinue) -and
    -not (Test-Path "$env:ProgramFiles\WSL\wslc.exe")) {
    Write-Warning 'wslc.exe was not found: agent-dev-container needs WSL 3.0.5 or later. Run: wsl --update'
}

$zip = Join-Path ([IO.Path]::GetTempPath()) "agent-dev-container-$([guid]::NewGuid()).zip"
try {
    Write-Host "Downloading the latest release of $repo"
    Invoke-WebRequest "https://github.com/$repo/releases/latest/download/agent-dev-container-windows-x64.zip" -OutFile $zip -UseBasicParsing
    New-Item -ItemType Directory $dir -Force | Out-Null
    Expand-Archive $zip $dir -Force
} finally {
    Remove-Item $zip -ErrorAction SilentlyContinue
}

# Read PATH unexpanded and keep its registry type, so entries such as %USERPROFILE%\bin stay as written.
$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')  # opens it if it exists
try {
    if (($key.GetValue('Path') -split ';') -notcontains $dir) {
        $userPath = $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
        $kind = if ($null -eq $userPath) { 'ExpandString' } else { $key.GetValueKind('Path') }
        $key.SetValue('Path', ((@($userPath, $dir) | Where-Object { $_ }) -join ';'), $kind)
        # Clearing a variable that doesn't exist changes nothing, but tells Windows the environment changed.
        [Environment]::SetEnvironmentVariable('AGENT_DEV_CONTAINER_UNUSED', [NullString]::Value, 'User')
        $env:Path += ";$dir"
        Write-Host "Added $dir to your PATH (open a new terminal to use it elsewhere)"
    }
} finally {
    $key.Dispose()
}
Write-Host "Installed agent-dev-container in $dir. In a project folder, run: agent-dev-container claude"
