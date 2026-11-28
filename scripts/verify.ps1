# Полная проверка проекта. Запуск из любого каталога:
#   powershell -File scripts\verify.ps1
# Exit code 0 только если все шаги зелёные. Всё, что скрипт запустил (сервер, мок), он сам останавливает.
# Реальные t.me / api.telegram.org не используются: только локальный мок и TSC_*_BASE.

$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $root 'target-verify' }
[System.Net.WebRequest]::DefaultWebProxy = $null

$FakeToken = '1234567:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'
$Needle = 'AAAAAAAAAAAAAAAAAAAA'
$results = New-Object System.Collections.Generic.List[object]

function Add-Result([string]$name, [bool]$ok, [string]$detail = '') {
    $results.Add([pscustomobject]@{ Name = $name; Ok = $ok; Detail = $detail })
    $tag = if ($ok) { 'PASS' } else { 'FAIL' }
    Write-Host ("[{0}] {1} {2}" -f $tag, $name, $detail) -ForegroundColor $(if ($ok) { 'Green' } else { 'Red' })
}

function Invoke-Native([string]$cmdline) {
    & cmd.exe /c "$cmdline 2>&1" | ForEach-Object { Write-Host $_ }
    return $LASTEXITCODE
}

# ───────────── 1-3. build, clippy, test ─────────────
Write-Host "== cargo build --release (target: $env:CARGO_TARGET_DIR)"
$buildOk = (Invoke-Native 'cargo build --release') -eq 0
Add-Result 'cargo build --release' $buildOk

Write-Host '== cargo clippy --all-targets -- -D warnings'
Add-Result 'cargo clippy -D warnings' ((Invoke-Native 'cargo clippy --all-targets -- -D warnings') -eq 0)

Write-Host '== cargo test (all)'
Add-Result 'cargo test' ((Invoke-Native 'cargo test') -eq 0)

# ───────────── 4. проверки веб-интерфейса ─────────────
Write-Host '== web checks'
$webFiles = Get-ChildItem -Path (Join-Path $root 'web') -File | Where-Object { $_.Extension -in '.html', '.js', '.css' }

function Find-Matches($files, [string]$pattern) {
    $files | Select-String -Pattern $pattern -AllMatches | ForEach-Object { "{0}:{1}: {2}" -f $_.Filename, $_.LineNumber, $_.Line.Trim() }
}

$ext = @(Find-Matches $webFiles 'https?://(?!127\.0\.0\.1|localhost|t\.me)')
Add-Result 'web: no external URLs' ($ext.Count -eq 0) ($ext -join ' | ')

# xmlns собирается конкатенацией: www.w3.org допустим, только если он ровно один и стоит внутри такой конкатенации
$w3 = @(Find-Matches $webFiles 'w3\.org')
$w3ok = ($w3.Count -eq 0) -or (($w3.Count -eq 1) -and ($w3[0] -match "'http:'\s*\+\s*'//www\.w3\.org/"))
Add-Result 'web: www.w3.org only inside a concatenation' $w3ok ($w3 -join ' | ')

$html = $webFiles | Where-Object Extension -eq '.html'
$inlineScript = @(Find-Matches $html '<script\b(?![^>]*\ssrc\s*=)')
$inlineScript += @(Find-Matches $html '<script\b[^>]*\ssrc\s*=[^>]*>\s*[^<\s]')
# обработчики on*= ищутся в разметке; в JS-строках (mock.js: тестовая XSS-строка) это данные
$inlineHandlers = @(Find-Matches $html '\son[a-z]+\s*=')
$styleAttr = @(Find-Matches $webFiles 'style\s*=\s*"')
$styleTag = @(Find-Matches $html '<style\b')
Add-Result 'web: no inline scripts' ($inlineScript.Count -eq 0) ($inlineScript -join ' | ')
Add-Result 'web: no on*= handlers' ($inlineHandlers.Count -eq 0) ($inlineHandlers -join ' | ')
Add-Result 'web: no style="..." / <style>' (($styleAttr.Count + $styleTag.Count) -eq 0) (($styleAttr + $styleTag) -join ' | ')

$dom = @(Find-Matches $webFiles 'innerHTML|outerHTML|insertAdjacentHTML|document\.write')
Add-Result 'web: no innerHTML/outerHTML/insertAdjacentHTML/document.write' ($dom.Count -eq 0) ($dom -join ' | ')

# ───────────── 5. --help == tests\fixtures\usage.txt ─────────────
$exe = Join-Path $env:CARGO_TARGET_DIR 'release\tinyscan.exe'
if ($buildOk -and (Test-Path $exe)) {
    Write-Host '== --help vs tests\fixtures\usage.txt'
    $work = Join-Path ([System.IO.Path]::GetTempPath()) ("tsc_verify_help_" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $work | Out-Null
    $saveTok = $env:TG_BOT_TOKEN; $saveChat = $env:TG_CHAT_ID
    Remove-Item Env:TG_BOT_TOKEN -ErrorAction SilentlyContinue; Remove-Item Env:TG_CHAT_ID -ErrorAction SilentlyContinue
    try {
        Push-Location $work
        # --help печатает USAGE в stderr (exit 2): пишем байты через cmd, а не через PowerShell-перенаправление
        & cmd.exe /c "`"$exe`" --help 2> `"$work\help_stderr.bin`" 1> `"$work\help_stdout.bin`""
        Pop-Location
        $want = [System.IO.File]::ReadAllBytes((Join-Path $root 'tests\fixtures\usage.txt'))
        $gotErr = [System.IO.File]::ReadAllBytes("$work\help_stderr.bin")
        $gotOut = [System.IO.File]::ReadAllBytes("$work\help_stdout.bin")
        $got = if ($gotErr.Length -gt 0) { $gotErr } else { $gotOut }
        $same = ($got.Length -eq $want.Length) -and ([Convert]::ToBase64String($got) -eq [Convert]::ToBase64String($want))
        Add-Result '--help is byte-identical to tests\fixtures\usage.txt' $same ("got {0} bytes, want {1}" -f $got.Length, $want.Length)
    } finally {
        $env:TG_BOT_TOKEN = $saveTok; $env:TG_CHAT_ID = $saveChat
        if (-not $saveTok) { Remove-Item Env:TG_BOT_TOKEN -ErrorAction SilentlyContinue }
        if (-not $saveChat) { Remove-Item Env:TG_CHAT_ID -ErrorAction SilentlyContinue }
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
} else {
    Add-Result '--help is byte-identical to tests\fixtures\usage.txt' $false 'no release binary (build failed)'
}

# ───────────── 6. заглушки ─────────────
Write-Host '== placeholders'
$stubFiles = Get-ChildItem -Path (Join-Path $root 'src'), (Join-Path $root 'tests') -Recurse -File -Include *.rs
$stubs = @(Find-Matches $stubFiles 'todo!|unimplemented!|#\[ignore|test\.skip|\.only\(')
Add-Result 'no todo!/unimplemented!/#[ignore]/test.skip in src and tests' ($stubs.Count -eq 0) ($stubs -join ' | ')

# ───────────── 7. сквозная проверка утечки токена ─────────────
function Read-HttpRequest($stream) {
    $buf = New-Object System.Collections.Generic.List[byte]
    $b = New-Object byte[] 1
    while ($true) {
        $n = $stream.Read($b, 0, 1)
        if ($n -le 0) { break }
        $buf.Add($b[0])
        $c = $buf.Count
        if ($c -ge 4 -and $buf[$c - 4] -eq 13 -and $buf[$c - 3] -eq 10 -and $buf[$c - 2] -eq 13 -and $buf[$c - 1] -eq 10) { break }
    }
    $head = [System.Text.Encoding]::ASCII.GetString($buf.ToArray())
    if ($head -match '(?im)^content-length:\s*(\d+)') {
        $left = [int]$Matches[1]
        $chunk = New-Object byte[] 4096
        while ($left -gt 0) {
            $n = $stream.Read($chunk, 0, [Math]::Min($left, $chunk.Length))
            if ($n -le 0) { break }
            $left -= $n
        }
    }
    return $head
}

if ($buildOk -and (Test-Path $exe)) {
    Write-Host '== token leak end-to-end'
    $work = Join-Path ([System.IO.Path]::GetTempPath()) ("tsc_verify_leak_" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $work | Out-Null
    $listener = $null; $ps = $null; $server = $null
    $mockLog = [System.Collections.Concurrent.ConcurrentQueue[string]]::new()
    $saved = @{}
    foreach ($k in 'TSC_UI_TOKEN', 'TSC_TME_BASE', 'TSC_BOT_API_BASE', 'TG_BOT_TOKEN', 'TG_CHAT_ID') { $saved[$k] = [Environment]::GetEnvironmentVariable($k) }
    try {
        # мок Bot API: на любой запрос отвечает 401 и эхом возвращает путь (с токеном) в description
        $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
        $listener.Start()
        $mockPort = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
        $ps = [powershell]::Create()
        $null = $ps.AddScript({
            param($l, $log, $reader)
            while ($true) {
                try { $client = $l.AcceptTcpClient() } catch { break }
                try {
                    $stream = $client.GetStream()
                    $head = & $reader $stream
                    $line = ($head -split "`r`n")[0]
                    $log.Enqueue($line)
                    $path = ($line -split ' ')[1]
                    $body = '{"ok":false,"error_code":401,"description":"Unauthorized: ' + $path + '"}'
                    $bytes = [System.Text.Encoding]::UTF8.GetBytes($body)
                    $resp = "HTTP/1.1 401 Unauthorized`r`nContent-Type: application/json`r`nContent-Length: $($bytes.Length)`r`nConnection: close`r`n`r`n"
                    $hb = [System.Text.Encoding]::ASCII.GetBytes($resp)
                    $stream.Write($hb, 0, $hb.Length); $stream.Write($bytes, 0, $bytes.Length); $stream.Flush()
                } catch { } finally { $client.Close() }
            }
        }).AddArgument($listener).AddArgument($mockLog).AddArgument(${function:Read-HttpRequest})
        $handle = $ps.BeginInvoke()

        $sessionToken = 'verify-' + [guid]::NewGuid().ToString('N')
        $env:TSC_UI_TOKEN = $sessionToken
        $env:TSC_BOT_API_BASE = "http://127.0.0.1:$mockPort"
        $env:TSC_TME_BASE = 'http://127.0.0.1:9'
        Remove-Item Env:TG_BOT_TOKEN -ErrorAction SilentlyContinue
        Remove-Item Env:TG_CHAT_ID -ErrorAction SilentlyContinue

        $outFile = Join-Path $work 'stdout.txt'; $errFile = Join-Path $work 'stderr.txt'
        $server = Start-Process -FilePath $exe -ArgumentList '--ui', '--port', '0', '--no-open' -WorkingDirectory $work `
            -RedirectStandardOutput $outFile -RedirectStandardError $errFile -PassThru -WindowStyle Hidden
        $port = $null
        for ($i = 0; $i -lt 200 -and -not $port; $i++) {
            Start-Sleep -Milliseconds 100
            if (Test-Path $outFile) {
                $m = [regex]::Match((Get-Content -Raw $outFile), 'http://127\.0\.0\.1:(\d+)/#s=')
                if ($m.Success) { $port = [int]$m.Groups[1].Value }
            }
            if ($server.HasExited) { break }
        }
        if (-not $port) { throw "server did not print its URL (exited=$($server.HasExited))" }
        if (Test-Path (Join-Path $work '.env')) { throw 'precondition: temp dir must not contain .env' }

        $base = "http://127.0.0.1:$port"
        $headers = @{ Authorization = "Bearer $sessionToken" }
        $bodies = New-Object System.Collections.Generic.List[string]
        function Call([string]$method, [string]$path, $obj = $null) {
            $p = @{ Uri = "$base$path"; Method = $method; Headers = $headers; UseBasicParsing = $true; TimeoutSec = 60 }
            if ($null -ne $obj) { $p.Body = ($obj | ConvertTo-Json -Compress); $p.ContentType = 'application/json' }
            try { $r = Invoke-WebRequest @p; $text = $r.Content }
            catch {
                $text = ''
                if ($_.Exception.Response) { $sr = New-Object System.IO.StreamReader($_.Exception.Response.GetResponseStream()); $text = $sr.ReadToEnd() }
                else { $text = $_.Exception.Message }
            }
            $bodies.Add($text)
            return $text
        }

        $put = Call 'PUT' '/api/telegram' @{ token = $FakeToken; chat_id = '424242'; enabled = $true }
        $testBody = Call 'POST' '/api/telegram/test'
        $null = Call 'GET' '/api/telegram'
        $null = Call 'GET' '/api/config'
        $null = Call 'GET' '/api/status'
        $logBody = Call 'GET' '/api/log'
        $null = Call 'GET' '/api/finds'
        $null = Call 'GET' '/api/presets'

        # контроли: проверка осмысленна только если токен реально дошёл до мока, а ответ о тесте — отказ
        $envText = Get-Content -Raw (Join-Path $work '.env')
        Add-Result 'leak e2e: token was written to .env of the temp dir (control)' ($envText.Contains($FakeToken))
        $reqLines = $mockLog.ToArray()
        Add-Result 'leak e2e: mock Bot API received the token in the URL (control)' (($reqLines.Count -ge 1) -and ($reqLines -join "`n").Contains($FakeToken)) ("requests=" + $reqLines.Count)
        $testJson = $testBody | ConvertFrom-Json
        Add-Result 'leak e2e: POST /api/telegram/test -> ok:false, "Bot API 401"' (($testJson.ok -eq $false) -and ([string]$testJson.error).StartsWith('Bot API 401')) ([string]$testJson.error)
        Add-Result 'leak e2e: detector self-check (needle is part of token, catches planted token)' ($FakeToken.Contains($Needle) -and ("x bot$FakeToken y").Contains($Needle) -and -not ('Bot API 401: Unauthorized').Contains($Needle))

        # остановить сервер до чтения файлов (flush), затем grep
        Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
        $server.WaitForExit(5000) | Out-Null
        Start-Sleep -Milliseconds 200

        $leaks = @()
        foreach ($n in 'stdout.txt', 'stderr.txt', 'config.json', 'finds.jsonl', 'seen.txt', 'presets.json') {
            $f = Join-Path $work $n
            if (Test-Path $f) { if ((Get-Content -Raw $f) -and (Get-Content -Raw $f).Contains($Needle)) { $leaks += $n } }
        }
        for ($i = 0; $i -lt $bodies.Count; $i++) { if ($bodies[$i].Contains($Needle)) { $leaks += "response#$i" } }
        if ($logBody.Contains($Needle)) { $leaks += '/api/log' }
        Add-Result 'leak e2e: no token in stdout/stderr/log/config.json/finds.jsonl/seen.txt/presets.json/API responses' ($leaks.Count -eq 0) ($leaks -join ',')
    } catch {
        Add-Result 'leak e2e' $false $_.Exception.Message
    } finally {
        if ($server -and -not $server.HasExited) { Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue }
        if ($listener) { try { $listener.Stop() } catch { } }
        if ($ps) { try { $ps.Stop() } catch { }; $ps.Dispose() }
        foreach ($k in $saved.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k]) }
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
} else {
    Add-Result 'leak e2e' $false 'no release binary (build failed)'
}

# ───────────── итог ─────────────
Write-Host ''
Write-Host '== summary'
foreach ($r in $results) { Write-Host ("{0,-6} {1}" -f $(if ($r.Ok) { 'PASS' } else { 'FAIL' }), $r.Name) }
$failed = @($results | Where-Object { -not $_.Ok })
if ($failed.Count -eq 0) { Write-Host 'ALL GREEN' -ForegroundColor Green; exit 0 }
Write-Host ("{0} check(s) failed" -f $failed.Count) -ForegroundColor Red
exit 1
