$ErrorActionPreference = 'Stop'

$api = 'http://localhost:8474/proxies'

$postgres = @{
    name = 'postgres'
    listen = '0.0.0.0:15432'
    upstream = 'postgres:5432'
    enabled = $true
} | ConvertTo-Json

$kafka = @{
    name = 'kafka'
    listen = '0.0.0.0:19092'
    upstream = 'redpanda:29092'
    enabled = $true
} | ConvertTo-Json

Invoke-RestMethod -Method Post -Uri $api -ContentType 'application/json' -Body $postgres
Invoke-RestMethod -Method Post -Uri $api -ContentType 'application/json' -Body $kafka
