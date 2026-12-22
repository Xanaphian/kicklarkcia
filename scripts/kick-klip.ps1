# "Kick Klip" kısayolunun çalıştırdığı dosya: site kapalıysa açar, sonra tarayıcıda gösterir.
$ErrorActionPreference = 'Stop'
$url = 'http://127.0.0.1:4950'
$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root 'target\release\kicklarkcia.exe'
$log = Join-Path $root 'data\site.log'
$errorLog = Join-Path $root 'data\site-hata.log'

function Show-Problem([string]$text) {
    Add-Type -AssemblyName System.Windows.Forms
    [void][System.Windows.Forms.MessageBox]::Show($text, 'Kick Klip', 'OK', 'Error')
}

function Test-Site {
    try {
        $status = Invoke-RestMethod -Uri "$url/api/status" -TimeoutSec 3
        return $null -ne $status.analysis_backend
    } catch {
        return $false
    }
}

# Arka arkaya çift tıklansa da ikinci kopya açılmasın.
$mutex = New-Object System.Threading.Mutex($false, 'Local\KickKlipBaslat')
$owned = $false
try {
    try { $owned = $mutex.WaitOne(40000) } catch [System.Threading.AbandonedMutexException] { $owned = $true }

    if (-not (Test-Site)) {
        if (Get-NetTCPConnection -LocalPort 4950 -State Listen -ErrorAction SilentlyContinue) {
            Show-Problem "Site açılamadı: 4950 numaralı adresi başka bir program kullanıyor ya da site yanıt vermiyor.`n`nBilgisayarı yeniden başlatıp tekrar dene."
            exit 1
        }
        if (-not (Test-Path -LiteralPath $exe)) {
            Show-Problem "Site dosyası bulunamadı:`n$exe`n`nProje klasörü taşınmış ya da silinmiş olabilir."
            exit 1
        }
        New-Item -ItemType Directory -Force -Path (Join-Path $root 'data') | Out-Null
        $site = Start-Process -FilePath $exe -WorkingDirectory $root -WindowStyle Hidden -PassThru `
            -RedirectStandardOutput $log -RedirectStandardError $errorLog
        $ready = $false
        for ($i = 0; $i -lt 60 -and -not $site.HasExited; $i++) {
            if (Test-Site) { $ready = $true; break }
            Start-Sleep -Milliseconds 500
        }
        if (-not $ready) {
            Show-Problem "Site başlatılamadı.`n`nAyrıntılar şu dosyada:`n$errorLog"
            exit 1
        }
    }
    Start-Process $url
} catch {
    Show-Problem "Site açılırken bir sorun oldu:`n$($_.Exception.Message)"
    exit 1
} finally {
    if ($owned) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
