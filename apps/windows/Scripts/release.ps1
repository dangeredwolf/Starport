# Build and publish a Windows release. See docs/releases.md for setup.
#
# usage: release.ps1 key       makes the key that updates are signed with. Only once, as apps only trust that one
#        release.ps1 build     makes everything there is to publish
#        release.ps1 publish   puts it on GitHub, and then tells the apps about it
param([Parameter(Mandatory)] [ValidateSet('key', 'build', 'publish')] [string] $Step)
$ErrorActionPreference = 'Stop'

$repo = 'dangeredwolf/starport'
$bucket = 'starport-releases'
$feed = 'updates/windows/appcast.xml'
$feedUrl = "https://starport.dangeredwolf.com/$feed"
$platforms = 'x64', 'ARM64'

$windows = (Resolve-Path "$PSScriptRoot\..").Path
$root = (Resolve-Path "$windows\..\..").Path
$out = "$windows\build\release"
$project = "$windows\Starport\Starport.csproj"
# Not in the repository, where it could be committed.
$keyFile = "$env:USERPROFILE\.starport\updates-windows.key"
$env:PATH += ";$env:USERPROFILE\.dotnet"

function Write-Step($message) { Write-Host "==> $message" }

# What programs say about errors is on the screen already.
function Assert-Success($message) { if ($LASTEXITCODE -ne 0) { throw $message } }

function Get-SigningTool {
    $sparkle = ([xml](Get-Content $project)).SelectSingleNode('//PackageReference[@Include="WinSparkle"]').Version
    $packages = if ($env:NUGET_PACKAGES) { $env:NUGET_PACKAGES } else { "$env:USERPROFILE\.nuget\packages" }
    $tool = "$packages\winsparkle\$sparkle\tools\winsparkle-tool.exe"
    if (-not (Test-Path $tool)) {
        dotnet restore $project -p:Platform=x64 --nologo -v:quiet | Out-Host
        Assert-Success 'WinSparkle could not be downloaded.'
    }
    $tool
}

function Get-PublicKey {
    $text = (& (Get-SigningTool) public-key --private-key-file $keyFile) -join "`n"
    Assert-Success "$keyFile could not be read."
    if ($text -notmatch 'Public key: (\S+)') { throw "There is no key in $keyFile." }
    $Matches[1]
}

function Get-TrustedKey { ([xml](Get-Content $project)).SelectSingleNode('//StarportUpdateKey').InnerText.Trim() }

function New-Key {
    if (Test-Path $keyFile) { throw "There is a key already, in $keyFile. Apps that people have only trust that one." }
    if (Get-TrustedKey) { throw "Starport.csproj has a key already. Copy the other half of it to $keyFile." }
    New-Item -ItemType Directory -Force (Split-Path $keyFile) | Out-Null
    & (Get-SigningTool) generate-key --file $keyFile | Out-Null
    Assert-Success 'The key could not be made.'
    $text = [IO.File]::ReadAllText($project)
    $text = $text.Replace('<StarportUpdateKey></StarportUpdateKey>', "<StarportUpdateKey>$(Get-PublicKey)</StarportUpdateKey>")
    [IO.File]::WriteAllText($project, $text)
    Write-Host @"
The public half of the key is in Starport.csproj now, to be committed.
The other half is in $keyFile. If you lose it, nobody gets updates any more. So put what is in it into your
password manager.
"@
}

function Protect-Xml($text) { [Security.SecurityElement]::Escape($text) }

function New-Release {
    if (git -C $root status --porcelain) { throw 'Commit your changes first.' }
    if (-not (Test-Path $notes)) { throw "Write what is new into release-notes/$version.md." }
    if (-not (Test-Path $keyFile)) { throw "There is no $keyFile. Run: release.ps1 key" }
    if ((Get-PublicKey) -ne (Get-TrustedKey)) { throw "The key in Starport.csproj is not the one in $keyFile." }

    if (Test-Path $out) { Remove-Item -Recurse -Force $out }
    New-Item -ItemType Directory $out | Out-Null

    $enclosures = foreach ($platform in $platforms) {
        Write-Step "Building Starport $version for $platform"
        & "$PSScriptRoot\make-installer.ps1" -Platform $platform -FeedUrl $feedUrl | Out-Host
        $name = "Starport-$version-$($platform.ToLower())-setup.exe"
        Copy-Item "$windows\build\installers\$name" $out
        $signature = & (Get-SigningTool) sign --private-key-file $keyFile "$out\$name"
        Assert-Success "$name could not be signed."
        & (Get-SigningTool) verify --public-key (Get-TrustedKey) --signature $signature "$out\$name" | Out-Host
        Assert-Success "The signature of $name is not valid."
        '<enclosure url="https://github.com/{0}/releases/download/v{1}/{2}" sparkle:os="windows-{3}" sparkle:edSignature="{4}" length="{5}" type="application/octet-stream"/>' -f
            $repo, $version, $name, $platform.ToLower(), $signature, (Get-Item "$out\$name").Length
    }

    Write-Step 'Writing the feed'
    # WinSparkle shows them in a browser, which knows no Markdown.
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
    $html = (gh api markdown -F "text=@$notes" -f mode=markdown) -join "`n"
    Assert-Success 'GitHub could not make a web page of the release notes. Run: gh auth login'
    $page = '<!doctype html><meta charset="utf-8"><style>:root { color-scheme: light dark } ' +
        "body { font: 14px 'Segoe UI', sans-serif; margin: 12px }</style>$html"
    $xml = @"
<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle">
<channel>
<title>Starport</title>
<item>
<title>Starport $version</title>
<pubDate>$([DateTime]::UtcNow.ToString('r'))</pubDate>
<sparkle:version>$version</sparkle:version>
<sparkle:minimumSystemVersion>10.0.17763</sparkle:minimumSystemVersion>
<description>$(Protect-Xml $page)</description>
$($enclosures -join "`n")
</item>
</channel>
</rss>
"@
    [xml]$xml | Out-Null
    [IO.File]::WriteAllText("$out\appcast.xml", $xml)
    [IO.File]::WriteAllText("$out\commit", (git -C $root rev-parse HEAD))
    Write-Step "Done. Try the installers in $out, and then run: release.ps1 publish"
}

# Whether what is there is what we have. Without a login, as the apps have none.
function Test-Download($url, $file) {
    $copy = "$out\download"
    curl.exe -fsSL --retry 5 --retry-all-errors -o $copy $url
    if ($LASTEXITCODE -ne 0) { return $false }
    $isSame = (Get-FileHash $copy).Hash -eq (Get-FileHash $file).Hash
    Remove-Item $copy
    $isSame
}

function Publish-Release {
    if (-not (Test-Path "$out\commit")) { throw 'Run: release.ps1 build' }
    $commit = [IO.File]::ReadAllText("$out\commit")
    $files = $platforms | ForEach-Object { "$out\Starport-$version-$($_.ToLower())-setup.exe" }
    foreach ($file in $files) { if (-not (Test-Path $file)) { throw 'Run: release.ps1 build' } }
    git -C $root fetch -q origin
    Assert-Success 'GitHub cannot be reached.'
    git -C $root merge-base --is-ancestor $commit origin/main
    Assert-Success 'Push what you have built to main first.'
    # Better now than when half of it is done.
    wrangler r2 bucket domain list $bucket | Out-Null
    Assert-Success ("wrangler cannot get at $bucket. Run 'wrangler login', or set CLOUDFLARE_ACCOUNT_ID if you " +
        'have several.')

    Write-Step 'Uploading to GitHub'
    # The other apps may have been there first, or this did not get to the end the last time.
    $releases = gh release list -R $repo --limit 1000 --json tagName --jq '.[].tagName'
    Assert-Success "There is no $repo on GitHub, or gh is not logged in."
    $existing = @()
    if ($releases -contains "v$version") {
        $existing = gh release view "v$version" -R $repo --json assets --jq '.assets[].name'
        Assert-Success 'GitHub does not say what is in the release.'
    } else {
        gh release create "v$version" -R $repo --target $commit --title "Starport $version" --notes-file $notes
        Assert-Success 'The release could not be made.'
    }
    foreach ($file in $files | Where-Object { $existing -notcontains (Split-Path -Leaf $_) }) {
        gh release upload "v$version" $file -R $repo
        Assert-Success "$file could not be uploaded."
    }

    Write-Step 'Checking that everybody can download it'
    foreach ($file in $files) {
        $url = "https://github.com/$repo/releases/download/v$version/$(Split-Path -Leaf $file)"
        if (-not (Test-Download $url $file)) {
            throw "$url is not what it should be. Nobody has been told about this version yet."
        }
    }

    Write-Step 'Telling the apps'
    wrangler r2 object put "$bucket/$feed" --remote --file "$out\appcast.xml" `
        --content-type 'application/xml; charset=utf-8' --cache-control no-cache
    Assert-Success 'The feed could not be uploaded.'
    if (-not (Test-Download $feedUrl "$out\appcast.xml")) { throw "$feedUrl is not what it should be." }
    Write-Step "Starport $version is out"
}

$version = ([xml](Get-Content "$windows\Directory.Build.props")).Project.PropertyGroup.Version
$notes = "$root\release-notes\$version.md"
switch ($Step) {
    'key' { New-Key }
    'build' { New-Release }
    'publish' { Publish-Release }
}
