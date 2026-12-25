# 在独立桥仓中组装 DSH 的 npm 包。只处理本次构建的发布文件，不读取用户安装目录。
#Requires -Version 7.2
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$source = Join-Path $root 'plugins/bgi'
$build = Join-Path $root 'target/bridge'
$stage = Join-Path $root 'target/tmp/npm-package'
$out = Join-Path $root 'dist'
$env:TEMP = $env:TMP = $env:TMPDIR = Split-Path -Parent $stage
$env:NODE_DISABLE_COMPILE_CACHE = '1'

$pkg = Get-Content -LiteralPath "$source/package.json" -Raw | ConvertFrom-Json -AsHashtable
$manifest = Get-Content -LiteralPath "$source/.pudding-plugin/manifest.json" -Raw | ConvertFrom-Json
$release = Get-Content -LiteralPath "$source/version.json" -Raw | ConvertFrom-Json
if ($pkg.name -cne 'pudding-bgi' -or $pkg.version -cnotmatch '^\d+\.\d+\.\d+$' -or
    $manifest.version -cne $pkg.version -or $release.version -cne $pkg.version -or
    $manifest.entry.run -cne './pudding-bgi-provider.exe' -or $pkg.scripts) {
    throw '请核对 BGI 插件名、版本、入口和发布脚本。'
}
if (Test-Path -LiteralPath $stage) { throw "暂存目录已存在，请核对上次组包内容：$stage" }
$null = New-Item -ItemType Directory -Path $stage
$null = New-Item -ItemType Directory -Path $out -Force

$files = [ordered]@{
    'LICENSE' = "$root/LICENSE"
    'pudding-bgi-provider.exe' = "$build/pudding-bgi-provider.exe"
    'bridge/bridge.config.example.json' = "$root/bgi-bridge/bridge.config.example.json"
}
foreach ($name in @('README.md', 'version.json', 'cordis.patch.yml', 'dsh.mjs',
                    '.pudding-plugin/manifest.json', '.pudding-plugin/icon.png')) {
    $files[$name] = "$source/$name"
}
foreach ($name in @('BgiBridge.Bootstrap.dll', 'BgiBridge.Injector.exe', 'BgiBridge.dll',
                    'BgiBridge.deps.json', 'BgiBridge.runtimeconfig.json', 'BgiBridge.Recovery.exe',
                    'BgiBridge.Recovery.dll', 'BgiBridge.Recovery.deps.json', 'BgiBridge.Recovery.runtimeconfig.json')) {
    $files["bridge/$name"] = "$build/$name"
}
$assets = git -C $source ls-files -- 'skills/*.md' 'resources/*.json' 'resources/dsh-skills/*/SKILL.md'
if ($LASTEXITCODE -ne 0 -or !$assets) { throw '无法读取插件资源清单。' }
foreach ($skill in 'bgi-assistant', 'bgi-operator', 'bgi-javascript') {
    if ("resources/dsh-skills/$skill/SKILL.md" -cnotin $assets) { throw "缺少 DSH 技能：$skill" }
}
foreach ($name in $assets) { $files[$name] = "$source/$name" }
foreach ($name in $files.Keys) {
    $file = Get-Item -LiteralPath $files[$name] -Force
    if ($file.LinkType -or $file.PSIsContainer -or !$file.Length) { throw "非法发布文件：$name" }
    $dest = Join-Path $stage $name
    $null = [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest))
    Copy-Item -LiteralPath $file.FullName -Destination $dest
}
$template = Get-Content -LiteralPath "$stage/bridge/bridge.config.example.json" -Raw | ConvertFrom-Json
if ($template.token -or $template.userDirectory) { throw '禁止打包本机连接设置。' }

# 仅公开完整成品，源码目录和 Pudding 的本地插件目录仍防止误发。
$pkg.Remove('private')
$pkg.repository = @{type='git'; url='git+https://github.com/Pudding-Player/Pudding-BGI-Bridge.git'}
$pkg | ConvertTo-Json -Depth 20 | Set-Content -LiteralPath "$stage/package.json" -Encoding utf8NoBOM
$packed = pnpm --dir $stage pack --pack-destination $out --json
if ($LASTEXITCODE -ne 0) { throw 'pnpm 组包失败。' }
$archive = Join-Path $out "pudding-bgi-$($pkg.version).tgz"
$contents = tar -tzf $archive
if ($LASTEXITCODE -ne 0) { throw '无法读取 npm 压缩包。' }
$expected = @('package/package.json') + @($files.Keys | ForEach-Object { "package/$_" })
$diff = Compare-Object -ReferenceObject $expected -DifferenceObject $contents -CaseSensitive
if ($diff) { throw "npm 包与文件清单不匹配：$($diff.InputObject -join ', ')" }
# 从实际上传的 tgz 中回读图标，避免只核对文件名或暂存目录。
if ($pkg.icon -cne './.pudding-plugin/icon.png') { throw '插件图标入口不匹配。' }
$start = [Diagnostics.ProcessStartInfo]::new('tar')
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardOutput = $true
foreach ($arg in @('-xOzf', $archive, 'package/.pudding-plugin/icon.png')) {
    $start.ArgumentList.Add($arg)
}
$reader = [Diagnostics.Process]::Start($start)
try {
    $iconHash = (Get-FileHash -InputStream $reader.StandardOutput.BaseStream -Algorithm SHA256).Hash
    $reader.WaitForExit()
    if ($reader.ExitCode -ne 0 -or $iconHash -ne (Get-FileHash -LiteralPath "$source/.pudding-plugin/icon.png").Hash) {
        throw 'npm 包内图标与源码不一致，停止上传。'
    }
    Write-Host "已核对 $($pkg.name)@$($pkg.version) 的图标 SHA-256 $iconHash"
} finally {
    $reader.Dispose()
}
Write-Host "$archive  $($contents.Count) 个文件  SHA-256 $((Get-FileHash -LiteralPath $archive).Hash)"
if ($env:GITHUB_ACTIONS -eq 'true') {
    "archive=dist/pudding-bgi-$($pkg.version).tgz" | Add-Content -LiteralPath $env:GITHUB_OUTPUT
}
