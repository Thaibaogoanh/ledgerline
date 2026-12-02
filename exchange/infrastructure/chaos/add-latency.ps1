param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('postgres', 'kafka')]
    [string]$Proxy,

    [int]$LatencyMs = 500,
    [int]$JitterMs = 100
)

$body = @{
    name = 'latency'
    type = 'latency'
    stream = 'downstream'
    toxicity = 1.0
    attributes = @{
        latency = $LatencyMs
        jitter = $JitterMs
    }
} | ConvertTo-Json -Depth 4

Invoke-RestMethod `
    -Method Post `
    -Uri "http://localhost:8474/proxies/$Proxy/toxics" `
    -ContentType 'application/json' `
    -Body $body
