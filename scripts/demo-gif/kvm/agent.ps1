# The guest's agent: runs every PowerShell script the host queues (kvm/srv.py
# serves the queue over HTTP). Started once in the guest's session by typing
#   powershell -w hidden -ep bypass -c iex(irm http://host.lan:8077/a)
# into the Run box (kvm/vm.md).
$base = 'http://host.lan:8077'
while ($true) {
    try {
        $r = Invoke-WebRequest -UseBasicParsing -Uri "$base/next" -TimeoutSec 5
        if ($r.StatusCode -eq 200) {
            $text = [Text.Encoding]::UTF8.GetString($r.Content)
            try { . ([scriptblock]::Create($text)) } catch { Invoke-WebRequest -UseBasicParsing -Method Put -Uri "$base/put/agent.err" -Body ($_ | Out-String) | Out-Null }
        } else { Start-Sleep -Milliseconds 30 }
    } catch { Start-Sleep -Milliseconds 300 }
}
