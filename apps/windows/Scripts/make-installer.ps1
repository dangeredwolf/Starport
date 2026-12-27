# Builds the app and puts it into an installer, in build\installers.
param(
    [ValidateSet('x64', 'ARM64')] [string] $Platform = 'x64',
    # Where the app looks for updates. Without it, it never does. Only release.ps1 sets this.
    [string] $FeedUrl = '',
    # To try out updates. Otherwise it is the one in Directory.Build.props.
    [string] $Version = '',
    [string] $UpdateKey = ''
)
$ErrorActionPreference = 'Stop'
$windows = Resolve-Path "$PSScriptRoot\.."
$app = "$windows\build\$Platform"
$env:PATH += ";$env:USERPROFILE\.dotnet"

if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
    throw 'This needs the .NET 10 SDK. See https://dotnet.microsoft.com/download'
}
$compiler = @("$env:LOCALAPPDATA\Programs", $env:ProgramFiles, ${env:ProgramFiles(x86)}) |
    ForEach-Object { "$_\Inno Setup 7\ISCC.exe" } | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $compiler) { throw 'This needs Inno Setup 7. Run: winget install JRSoftware.InnoSetup.7' }
if (-not $Version) { $Version = ([xml](Get-Content "$windows\Directory.Build.props")).Project.PropertyGroup.Version }
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "'$Version' is not a version" }

# Nothing from the last time may get into the installer.
if (Test-Path $app) { Remove-Item -Recurse -Force $app }
$options = @("-p:Platform=$Platform", "-p:Version=$Version", "-p:StarportFeedUrl=$FeedUrl")
if ($UpdateKey) { $options += "-p:StarportUpdateKey=$UpdateKey" }
dotnet publish "$windows\Starport" -c Release -o $app --nologo -v:quiet @options
if ($LASTEXITCODE -ne 0) { throw 'The app could not be built.' }

& $compiler /Qp "/DVersion=$Version" "/DPlatform=$($Platform.ToLower())" "/DSource=$app" `
    "/DOutput=$windows\build\installers" "$windows\Installer\Starport.iss"
if ($LASTEXITCODE -ne 0) { throw 'The installer could not be built.' }
