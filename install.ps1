# Install a prebuilt hrn-desk for Windows from GitHub Releases.
#
#   irm https://raw.githubusercontent.com/hrn-rs/hrn-desk/main/install.ps1 | iex
#
# Env: HRN_DESK_VERSION (tag such as v0.1.5, default latest), HRN_DESK_INSTALL_DIR (default
# $env:LOCALAPPDATA\hrn\bin, next to hrn), HRN_DESK_NO_MODIFY_PATH=1 to leave the User PATH alone,
# HRN_DESK_NO_SHORTCUT=1 (or -NoShortcut when run as a file) to skip the Start Menu shortcut.
# HRN_DESK_DOWNLOAD_BASE takes the archives from another URL or a local directory instead of
# the GitHub release, and HRN_DESK_START_MENU_DIR puts the shortcut elsewhere (both for tests).
# Works on Windows PowerShell 5.1 and PowerShell 7+.

param([switch]$NoShortcut)

& {
    Set-StrictMode -Version 2.0
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $repo = 'hrn-rs/hrn-desk'

    function Fail([string]$msg) {
        throw "hrn-desk-install: $msg"
    }

    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        Fail 'install.ps1 is for Windows; use install.sh on Linux and macOS'
    }
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne 'AMD64') {
        Fail "no prebuilt binary for Windows $arch; build from source: https://github.com/$repo#build-from-source"
    }
    $target = 'x86_64-pc-windows-msvc'

    $version = if ($env:HRN_DESK_VERSION) { $env:HRN_DESK_VERSION } else { 'latest' }
    if ($version -cnotmatch '^(latest|v?[0-9][A-Za-z0-9.+-]*)$') {
        Fail "invalid HRN_DESK_VERSION: $version"
    }
    if ($env:HRN_DESK_DOWNLOAD_BASE) {
        $base = $env:HRN_DESK_DOWNLOAD_BASE.TrimEnd('/', '\')
    } elseif ($version -eq 'latest') {
        $base = "https://github.com/$repo/releases/latest/download"
    } else {
        if (-not $version.StartsWith('v')) { $version = "v$version" }
        $base = "https://github.com/$repo/releases/download/$version"
    }

    $installDir = if ($env:HRN_DESK_INSTALL_DIR) {
        $env:HRN_DESK_INSTALL_DIR
    } elseif ($env:LOCALAPPDATA) {
        Join-Path $env:LOCALAPPDATA 'hrn\bin'
    } else {
        Fail 'LOCALAPPDATA is not set; set HRN_DESK_INSTALL_DIR'
    }
    $installDir = [IO.Path]::GetFullPath($installDir)

    # Windows PowerShell 5.1 may default to TLS 1.0.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    function Fetch([string]$name, [string]$out) {
        if (Test-Path -LiteralPath $base -PathType Container) {
            Copy-Item -LiteralPath (Join-Path $base $name) -Destination $out
        } else {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$name" -OutFile $out
        }
    }

    $asset = "hrn-desk-$target.zip"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("hrn-desk-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    $exe = Join-Path $installDir 'hrn-desk.exe'
    try {
        Write-Host "hrn-desk-install: downloading $asset ($version)"
        $zip = Join-Path $tmp $asset
        $sums = Join-Path $tmp 'SHA256SUMS.txt'
        Fetch $asset $zip
        Fetch 'SHA256SUMS.txt' $sums

        $expected = $null
        foreach ($line in [IO.File]::ReadAllLines($sums)) {
            $parts = $line.Trim() -split '\s+'
            if ($parts.Count -ge 2 -and $parts[1].TrimStart('*') -ceq $asset) {
                $expected = $parts[0].ToLowerInvariant()
                break
            }
        }
        if (-not $expected -or $expected -notmatch '^[0-9a-f]{64}$') {
            Fail "$asset is not listed in SHA256SUMS.txt"
        }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
            Fail "SHA-256 mismatch for ${asset}: expected $expected, got $actual"
        }
        Write-Host 'hrn-desk-install: SHA-256 verified'

        $unpacked = Join-Path $tmp 'x'
        Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
        $src = Join-Path $unpacked 'hrn-desk.exe'
        if (-not (Test-Path -LiteralPath $src -PathType Leaf)) { Fail "hrn-desk.exe missing from $asset" }
        New-Item -ItemType Directory -Force -Path $installDir | Out-Null
        $staged = "$exe.new"
        Copy-Item -LiteralPath $src -Destination $staged -Force
        if (Test-Path -LiteralPath $exe) {
            # A running hrn-desk.exe cannot be overwritten, but it can be renamed.
            $old = "$exe.old"
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
            Move-Item -LiteralPath $exe -Destination $old -Force
        }
        Move-Item -LiteralPath $staged -Destination $exe -Force
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "hrn-desk-install: installed to $installDir"

    if ($env:HRN_DESK_NO_MODIFY_PATH -eq '1') {
        Write-Host 'hrn-desk-install: HRN_DESK_NO_MODIFY_PATH=1, User PATH left unchanged'
    } else {
        if ($installDir.Contains(';')) { Fail "install dir contains ';', refusing to add it to PATH: $installDir" }
        # Read and write the raw registry value: [Environment]::SetEnvironmentVariable would
        # store REG_SZ and expand every %VAR% already in the User PATH.
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
            $userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $entries = @($userPath.Split(';') | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') })
            if ($entries -notcontains $installDir.TrimEnd('\')) {
                $newPath = if ($userPath) { $userPath.TrimEnd(';') + ";$installDir" } else { $installDir }
                $key.SetValue('Path', $newPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                Add-Type -Namespace HrnDeskInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
                $res = [UIntPtr]::Zero
                [void][HrnDeskInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)
                Write-Host "hrn-desk-install: added $installDir to the User PATH (open a new terminal to pick it up)"
            }
        } finally {
            $key.Close()
        }
        if (($env:Path.Split(';') | ForEach-Object { $_.TrimEnd('\') }) -notcontains $installDir.TrimEnd('\')) {
            $env:Path = "$env:Path;$installDir"
        }
    }

    if ($NoShortcut -or $env:HRN_DESK_NO_SHORTCUT -eq '1') {
        Write-Host 'hrn-desk-install: Start Menu shortcut skipped'
    } else {
        $programs = if ($env:HRN_DESK_START_MENU_DIR) {
            $env:HRN_DESK_START_MENU_DIR
        } else {
            Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
        }
        $lnk = Join-Path $programs 'hrn desk.lnk'
        try {
            New-Item -ItemType Directory -Force -Path $programs | Out-Null
            # Rewritten from scratch, so a reinstall to another directory leaves no stale target.
            Remove-Item -LiteralPath $lnk -Force -ErrorAction SilentlyContinue
            $shell = New-Object -ComObject WScript.Shell
            try {
                $sc = $shell.CreateShortcut($lnk)
                $sc.TargetPath = $exe
                $sc.WorkingDirectory = $installDir
                $sc.IconLocation = "$exe,0"
                $sc.Description = 'hrn desk'
                $sc.Save()
            } finally {
                [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
            }
            Write-Host "hrn-desk-install: Start Menu shortcut $lnk"
        } catch {
            Write-Warning "hrn-desk-install: Start Menu shortcut not created: $_"
        }
    }

    # hrn-desk.exe is a GUI-subsystem binary: its stdout only arrives through a pipe.
    $v = & $exe --version | Out-String
    if ($LASTEXITCODE -ne 0) { Fail 'hrn-desk --version failed' }
    Write-Host $v.Trim()
}
