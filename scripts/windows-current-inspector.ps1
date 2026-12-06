# Windows PowerShell 5.1 driver for the ignored NTFS current-read integration test.
param(
    [string]$BrowserProbe,
    [ValidateSet('EventChild','VolumeActivity','RecoverVolume','RecoverEvent','Replacement','Parallel','Consolidation','ObservationAdd')][string]$ContinuityControl
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Net.Http
$edge = $env:POINTBREAK_NTFS_BROWSER
$clientHandler = [Net.Http.HttpClientHandler]::new()
$clientHandler.UseProxy = $false
$clientHandler.AllowAutoRedirect = $false
$http = [Net.Http.HttpClient]::new($clientHandler)
$http.Timeout = [TimeSpan]::FromSeconds(100)
$server = $null
$browser = $null
$socket = $null
$token = ''
$seq = 0
$caseCompleted = $false
$utf8 = [Text.UTF8Encoding]::new($false)
function Require($condition, [string]$message) { if (-not $condition) { throw $message } }
function Save([string]$name, $value) {
    [IO.File]::WriteAllText((Join-Path $evidence $name), ($value | ConvertTo-Json -Depth 20), $utf8)
}
function Fetch([string]$url, [string]$bearer='', [Net.Http.HttpMethod]$method=[Net.Http.HttpMethod]::Get) {
    $req = [Net.Http.HttpRequestMessage]::new($method,$url)
    if ($bearer) { $req.Headers.Authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new('Bearer',$bearer) }
    try {
        $reply = $http.SendAsync($req).GetAwaiter().GetResult()
        try {
            $text = $reply.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            return @{status=[int]$reply.StatusCode; body=($text | ConvertFrom-Json)}
        } finally { $reply.Dispose() }
    } finally { $req.Dispose() }
}
function MoveOutsideStore([string]$first, [string]$second, [int]$pairs) {
    for ($i=0; $i -lt $pairs; $i++) {
        [IO.File]::Move($first,$second)
        [IO.File]::Move($second,$first)
    }
}
function CheckContinuity([string]$control) {
    $recovery=Fetch ($origin+'/api/derived-access/retry') $token ([Net.Http.HttpMethod]::Post)
    Save 'recovery-request.json' $recovery
    Require ($recovery.status -eq 200) 'Explicit rebuild request failed'
    $publications=Join-Path $store 'derived\publications'
    $watch=[Diagnostics.Stopwatch]::StartNew()
    do {
        if ((Test-Path -LiteralPath $publications) -and @(Get-ChildItem -File -LiteralPath $publications).Count -eq 1) { break }
        Start-Sleep -Milliseconds 150
    } while ($watch.Elapsed.TotalSeconds -lt 60)
    Save 'recovery-status.json' (Fetch ($origin+'/api/derived-access/status') $token)
    Require ((Test-Path -LiteralPath $publications) -and @(Get-ChildItem -File -LiteralPath $publications).Count -eq 1) 'Expected one published generation'
    $after=Fetch ($origin+$changes) $token
    Save 'after-recovery.json' $after
    Require ($after.status -eq 200) 'Published Changes read failed; see after-recovery.json'
    $stamp=$after.body.projectionStamp
    Require ($stamp -cmatch '^sha256:[a-f0-9]{64}$') 'Recovered Changes omitted its stamp'
    $revision=$capture.revision
    $exact=$origin+'/api/v2/changes/'+[uri]::EscapeDataString($capture.changeId)+'/revisions/'+[uri]::EscapeDataString($revision.revisionId)+'?artifactHash='+[uri]::EscapeDataString($revision.objectArtifactContentHash)

    # A small rename outside the repository must preserve the exact read.
    $first=Join-Path $base 'volume-activity-a'
    $second=Join-Path $base 'volume-activity-b'
    [IO.File]::Open($first,'CreateNew','Write','None').Dispose()
    MoveOutsideStore $first $second 1
    $positive=Fetch $exact $token
    Save 'exact-with-unrelated-activity.json' $positive
    Require ($positive.status -eq 200) 'Exact read after unrelated activity failed; see exact-with-unrelated-activity.json'
    $doc=$positive.body
    Require ($doc.schema -ceq 'pointbreak.review-change-revision' -and $doc.version -eq 1 -and $doc.projectionStamp -ceq $stamp -and $doc.changeId -ceq $capture.changeId -and $doc.revision.revisionId -ceq $revision.revisionId -and $doc.revision.objectArtifactContentHash -ceq $revision.objectArtifactContentHash -and $doc.revisionCurrency -ceq 'current') 'Exact read differs from the captured Revision or published generation'
    Write-Output 'PASS exact current Revision after unrelated NTFS activity (HTTP 200)'

    if ($control -ceq 'EventChild') {
        # Removing our new file restores the directory contents, but leaves real journal evidence.
        $probe=Join-Path $store 'events\continuity-probe.tmp'
        [IO.File]::Open($probe,'CreateNew','Write','None').Dispose()
        [IO.File]::Delete($probe)
        $verdict='Changed'
        $mechanism='continuous NTFS journal interval contains an event-carrier change'
    } else {
        # Each of 10,000 same-volume renames has an old-name and a new-name record.
        MoveOutsideStore $first $second 5000
        $verdict='Indeterminate'
        $mechanism='NTFS journal byte work cap was exhausted'
    }
    $refusal=Fetch $exact $token
    Save 'exact-after-control.json' $refusal
    Require ($refusal.status -eq 503 -and $refusal.body.schema -ceq 'pointbreak.inspect-change-projection-error' -and $refusal.body.code -ceq 'projection_unstable' -and $refusal.body.retryable -eq $true) 'Expected retryable exact-route refusal; see exact-after-control.json'
    $message=$refusal.body.message
    Require ($message.Contains("verdict=$verdict, source_identity_matches=true, mechanism=$mechanism,")) ("Unexpected native refusal: "+$message)
    $counts=[regex]::Match($message,'native_bytes_examined=([0-9]+), native_records_examined=([0-9]+)\)')
    Require $counts.Success 'Missing native scan counts'
    $bytes=[long]$counts.Groups[1].Value
    $records=[long]$counts.Groups[2].Value
    Require ($bytes -gt 0 -and $bytes -le 1MB -and $records -gt 0 -and $records -le 17476) 'Invalid bounded scan counts'
    if ($control -cne 'EventChild') { Require ($bytes + 64KB -gt 1MB) 'Byte limit reported with capacity for another page' }
    Write-Output ("PASS "+$control+" (HTTP 503): "+$message)
    if ($control -ceq 'RecoverEvent') {
        # The exact read exhausted its ordinary budget before this transient change.
        $probe=Join-Path $store 'events\recovery-transient.tmp'
        [IO.File]::Open($probe,'CreateNew','Write','None').Dispose()
        [IO.File]::Delete($probe)
        $previous=@(Get-ChildItem -File -LiteralPath $publications)[0]
        $previousHash=(Get-FileHash -LiteralPath $previous.FullName).Hash
        $retry=Fetch ($origin+'/api/derived-access/retry') $token ([Net.Http.HttpMethod]::Post)
        Require ($retry.status -eq 200) 'Recovery control was refused'
        $watch.Restart()
        do {
            $result=Fetch ($origin+'/api/derived-access/status') $token
            if ($result.body.child.lastCompletedKind -ceq 'rebuild' -and $result.body.child.lastCompletedOutcome -ceq 'failed') { break }
            Start-Sleep -Milliseconds 150
        } while ($watch.Elapsed.TotalSeconds -lt 60)
        Save 'refused-recovery-status.json' $result
        Require ($result.body.child.detail -like '*NTFS recovery found an event-directory change*') 'Expected explicit event-directory refusal'
        Require (@(Get-ChildItem -File -LiteralPath $publications).Count -eq 1 -and (Get-FileHash -LiteralPath $previous.FullName).Hash -ceq $previousHash) 'Refused recovery altered the publication'
        $blocked=Fetch $exact $token
        Save 'exact-after-refused-recovery.json' $blocked
        Require ($blocked.status -eq 503 -and $blocked.body.code -ceq 'projection_unstable') 'Current read accepted after refused recovery'
        Write-Output 'PASS transient event refused recovery and preserved the original publication'
    }

}
function DevTools([string]$method, $params=@{}) {
    $script:seq += 1
    $request = @{id=$seq; method=$method; params=$params} | ConvertTo-Json -Depth 12 -Compress
    $bytes = $utf8.GetBytes($request)
    $deadline = [Threading.CancellationTokenSource]::new([TimeSpan]::FromSeconds(100))
    try {
        $null = $socket.SendAsync([ArraySegment[byte]]::new($bytes),'Text',$true,$deadline.Token).GetAwaiter().GetResult()
        do {
            $stream = [IO.MemoryStream]::new()
            try {
                $buffer = [byte[]]::new(65536)
                do {
                    $part = $socket.ReceiveAsync([ArraySegment[byte]]::new($buffer),$deadline.Token).GetAwaiter().GetResult()
                    Require ($part.MessageType -eq 'Text') 'Browser closed its test connection'
                    $stream.Write($buffer,0,$part.Count)
                    Require ($stream.Length -lt 8MB) 'Browser reply exceeded bound'
                } until ($part.EndOfMessage)
                $doc = $utf8.GetString($stream.ToArray()) | ConvertFrom-Json
            } finally { $stream.Dispose() }
        } until ($doc.PSObject.Properties['id'] -and $doc.id -eq $seq)
        Require (-not $doc.PSObject.Properties['error']) ("Browser command failed: "+$method)
        return $doc.result
    } finally { $deadline.Dispose() }
}
function Evaluate([string]$expression) {
    $r = DevTools 'Runtime.evaluate' @{expression=$expression; returnByValue=$true; awaitPromise=$true}
    if ($r.PSObject.Properties['exceptionDetails']) { throw 'Inspector DOM assertion failed' }
    return $r.result.value
}
function WaitPage([string]$expression,[string]$reason) {
    $watch=[Diagnostics.Stopwatch]::StartNew()
    do {
        if (Evaluate $expression) { return }
        Start-Sleep -Milliseconds 200
    } while ($watch.Elapsed.TotalSeconds -lt 90)
    throw $reason
}
function CheckCurrentRefs($refs, $captures) {
    Require ($refs.Count -eq $captures.Count) 'Unexpected number of current Revisions'
    foreach ($item in $captures) {
        $matches=@($refs | Where-Object {
            $_.revisionId -ceq $item.revision.revisionId -and $_.objectArtifactContentHash -ceq $item.revision.objectArtifactContentHash
        })
        Require ($matches.Count -eq 1) 'Current Revision differs from signed capture'
    }
}
function ReadCurrentChoices($captures) {
    WaitPage ('typeof window.__ntfsRecovery === "undefined" && document.querySelectorAll("#detail-body .detail-current-revisions button").length === '+$captures.Count) 'Inspector did not render the expected current choices'
    $buttons=@(Evaluate @'
[...document.querySelectorAll('#detail-body .detail-current-revisions button')].map(b => ({
    changeId:b.dataset.changeId, revisionId:b.dataset.revisionId, objectArtifactContentHash:b.dataset.artifactHash,
    visible:b.getBoundingClientRect().width>0 && b.getBoundingClientRect().height>0, label:b.getAttribute('aria-label')
}))
'@
    )
    CheckCurrentRefs $buttons $captures
    foreach ($button in $buttons) {
        Require ($button.visible -and $button.changeId -ceq $captures[0].changeId -and $button.label -like 'Current Revision:*' -and $button.label.Contains($button.revisionId) -and $button.label.Contains($button.objectArtifactContentHash)) 'Rendered Current Revision control differs from captured identity'
    }
    return $buttons
}
function OpenCurrentChoice($receipt) {
    $change=ConvertTo-Json -InputObject $receipt.changeId -Compress
    $revision=ConvertTo-Json -InputObject $receipt.revision.revisionId -Compress
    $artifact=ConvertTo-Json -InputObject $receipt.revision.objectArtifactContentHash -Compress
    $clicked=Evaluate @"
(() => {
    const buttons=[...document.querySelectorAll('#detail-body .detail-current-revisions button')];
    const matches=buttons.filter(b=>b.dataset.changeId===$change && b.dataset.revisionId===$revision && b.dataset.artifactHash===$artifact);
    if (matches.length!==1 || matches[0].disabled || !matches[0].getBoundingClientRect().width) return false;
    matches[0].click();
    return true;
})()
"@
    Require $clicked 'Could not select the exact current Revision control'
}
function CheckConsolidationGraph($doc, $original, $peer, $successor) {
    Require ($doc.summary.topology -ceq 'consolidation') 'Change detail did not show consolidation'
    CheckCurrentRefs @($doc.currentRevisionRefs) @($successor)
    Require ($doc.effectiveSupersedes.Count -eq 2) 'Expected two effective supersession edges'
    foreach ($predecessor in @($original,$peer)) {
        $count=0
        foreach ($edge in $doc.effectiveSupersedes) {
            if ($edge.Count -eq 2 -and
                $edge[0].revisionId -ceq $successor.revision.revisionId -and
                $edge[0].objectArtifactContentHash -ceq $successor.revision.objectArtifactContentHash -and
                $edge[1].revisionId -ceq $predecessor.revision.revisionId -and
                $edge[1].objectArtifactContentHash -ceq $predecessor.revision.objectArtifactContentHash) { $count++ }
        }
        Require ($count -eq 1) 'Consolidation edge differs from the captured Revisions'
    }
}
function CheckAdvanceDetail($original, $next, $event, [string]$stamp, [string]$intent, $peer=$null, $peerEvent=$null) {
    $members=@{A=$original;B=$next}
    $observations=@{A=$event}
    $sides=@('B','A')
    if ($intent -ceq 'Consolidation') {
        $members.B=$peer
        $members.C=$next
        $observations.B=$peerEvent
        $sides=@('C','A','B')
    }
    foreach ($side in $sides) {
        $receipt=$members[$side]
        $revision=$receipt.revision
        $path='/changes/'+[uri]::EscapeDataString($receipt.changeId)+'/revisions/'+[uri]::EscapeDataString($revision.revisionId)+'?artifactHash='+[uri]::EscapeDataString($revision.objectArtifactContentHash)
        $hash='#'+$path
        if ($side -ceq 'A' -and $intent -ceq 'Parallel') {
            $changeRoute='#/changes/'+[uri]::EscapeDataString($original.changeId)
            $null=Evaluate ('location.hash='+(ConvertTo-Json -Compress -InputObject $changeRoute))
            $null=ReadCurrentChoices @($original,$next)
            OpenCurrentChoice $original
        } elseif ($side -cne $sides[0]) {
            $null=Evaluate ('location.hash='+(ConvertTo-Json -Compress -InputObject $hash))
        }
        $key=ConvertTo-Json -Compress -InputObject ($hash+':'+$stamp)
        WaitPage ("document.querySelector('#detail-body')?.dataset.changeReadingKey === "+$key) ("Exact "+$side+" did not render at the published stamp")
        $reply=Fetch ($origin+'/api/v2'+$path) $token
        Save ($intent.ToLowerInvariant()+"-exact-"+$side+".json") $reply
        Require ($reply.status -eq 200) ("Exact "+$side+" returned HTTP "+$reply.status)
        $doc=$reply.body
        Require ($doc.schema -ceq 'pointbreak.review-change-revision' -and $doc.changeId -ceq $receipt.changeId -and $doc.revision.revisionId -ceq $revision.revisionId -and $doc.revision.objectArtifactContentHash -ceq $revision.objectArtifactContentHash -and $doc.projectionStamp -ceq $stamp) ("Exact "+$side+" differed from the signed capture")
        $view=Evaluate @'
(() => {
 const detail=document.querySelector('#detail-body');
 const cards=[...detail.querySelectorAll('article[data-fact-id]')];
 return {text:detail.innerText, route:location.hash, cards:cards.map(c=>({id:c.dataset.factId,text:c.innerText,visible:c.getBoundingClientRect().height>0}))};
})()
'@
        Require ($view.route -ceq $hash) ("Unexpected route for "+$side)
        $signed=$observations[$side]
        $currency=if ($signed -and $intent -cne 'Parallel') {'stale_by_supersession'} else {'current'}
        $relation=if ($currency -ceq 'current') {'current'} else {'superseded'}
        Require ($doc.revisionCurrency -ceq $currency -and $doc.relationClassification -ceq $relation) ("Unexpected exact currency or relation on "+$side)
        Require (@($doc.factPorts).Count -eq 0) ("Unexpected fact port on "+$side)
        foreach ($other in $observations.Keys) {
            if ($other -cne $side) {
                Require (-not $view.text.Contains($observations[$other].payload.title)) ("Inspector displayed another Revision's observation on "+$side)
            }
        }
        $contentProperty=$doc.PSObject.Properties['factContentPresentations']
        if (-not $signed) {
            Require (@($doc.factPresentations).Count -eq 0 -and (-not $contentProperty -or @($contentProperty.Value.PSObject.Properties).Count -eq 0)) ("Unexpected review evidence on "+$side)
            Require (@($view.cards).Count -eq 0) ("Inspector displayed a fact card on "+$side)
        } else {
            $factId=$signed.payload.observationId
            $title=$signed.payload.title
            Require (@($doc.factPresentations).Count -eq 1 -and $contentProperty -and @($contentProperty.Value.PSObject.Properties).Count -eq 1) ("Expected one original observation on "+$side)
            $fact=$doc.factPresentations[0]
            Require ($signed.payload.target.kind -ceq 'revision' -and $signed.payload.target.revisionId -ceq $revision.revisionId -and $fact.family -ceq 'observation' -and $fact.factId -ceq $factId -and $fact.recordingEventId -ceq $signed.eventId -and $fact.originRevision.revisionId -ceq $revision.revisionId -and $fact.originRevision.objectArtifactContentHash -ceq $revision.objectArtifactContentHash -and $fact.target.kind -ceq 'revision' -and $fact.target.revisionId -ceq $revision.revisionId) ("Signed observation or exact origin differs on "+$side)
            $content=$contentProperty.Value.PSObject.Properties[$factId].Value.content
            Require ($content.title -ceq $title) ("Published observation content differs on "+$side)
            Require (@($view.cards).Count -eq 1 -and $view.cards[0].id -ceq $factId -and $view.cards[0].visible -and $view.cards[0].text.Contains($title)) ("Inspector did not show the original observation on "+$side)
        }
        $photo=DevTools 'Page.captureScreenshot' @{format='png'}
        [IO.File]::WriteAllBytes((Join-Path $evidence ("inspector-revision-"+$side+".png")),[Convert]::FromBase64String($photo.data))
    }
    if ($intent -ceq 'Consolidation') {
        Write-Output 'PASS Inspector shows only C as current and each signed observation only on its original predecessor'
    } elseif ($intent -ceq 'Parallel') {
        Write-Output 'PASS Inspector shows both A and B as current and the signed observation only on A'
    } else {
        Write-Output 'PASS Inspector shows only B as current; the original signed observation is visible on superseded A and absent on B'
    }
}
function Launch([string]$exe,[string]$arguments,[bool]$product) {
    $info=[Diagnostics.ProcessStartInfo]::new($exe,$arguments)
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.RedirectStandardOutput=$true
    $info.RedirectStandardError=$true
    if ($product) {
        $info.RedirectStandardInput=$true
        $info.WorkingDirectory=$repo
        foreach ($k in @($info.EnvironmentVariables.Keys)) {
            if ($k -like 'GIT_*' -or $k -like 'POINTBREAK_*') { $info.EnvironmentVariables.Remove($k) }
        }
        $info.EnvironmentVariables['POINTBREAK_DERIVED_ACCESS']='sqlite-wal-bodyless-v1'
        $info.EnvironmentVariables['POINTBREAK_ACTOR_ID']='actor:consumer-test'
        $info.EnvironmentVariables['POINTBREAK_HOME']=$privateHome
        $info.EnvironmentVariables['HOME']=$privateHome
        $info.EnvironmentVariables['GIT_CONFIG_GLOBAL']=Join-Path $privateHome 'empty.gitconfig'
        $info.EnvironmentVariables['GIT_CONFIG_NOSYSTEM']='1'
        $info.EnvironmentVariables['PATH']=(Split-Path $env:POINTBREAK_NTFS_GIT)+';'+$env:SystemRoot+'\System32;'+$env:SystemRoot
    }
    return [Diagnostics.Process]::Start($info)
}
function StopTree($process) {
    if ($null -ne $process -and -not $process.HasExited) {
        # The retained Process handle identifies the private test root through teardown.
        $null=$process.Handle
        & "$env:SystemRoot\System32\taskkill.exe" /PID $process.Id /T /F | Out-Null
        Require ($process.WaitForExit(8000)) 'Test-owned process tree did not exit'
    }
}
try {
    if ($BrowserProbe) {
        $profile=$BrowserProbe
    } else {
        $base=$env:POINTBREAK_NTFS_FIXTURE
        $repo=Join-Path $base 'repo'
        $privateHome=Join-Path $base 'home'
        $store=Join-Path $repo '.git\pointbreak'
        $evidence=Join-Path $base 'evidence'
        $capture=Get-Content -Raw -LiteralPath (Join-Path $evidence 'capture.stdout') | ConvertFrom-Json
        $parallelCase=$ContinuityControl -ceq 'Parallel'
        $consolidationCase=$ContinuityControl -ceq 'Consolidation'
        $peer=$null
        $peerEvent=$null
        $advanceCase=$ContinuityControl -in @('Replacement','Parallel','Consolidation','ObservationAdd')
        if ($advanceCase) {
            $original=$capture
            $captureName=if ($ContinuityControl -ceq 'ObservationAdd') {'replacement-b.stdout'} else {$ContinuityControl.ToLowerInvariant()+'-b.stdout'}
            if ($consolidationCase) {
                $captureName='consolidation-c.stdout'
                $peer=Get-Content -Raw -LiteralPath (Join-Path $evidence 'parallel-b.stdout') | ConvertFrom-Json
                $peerEvent=Get-Content -Raw -LiteralPath (Join-Path $evidence 'observation-b.json') | ConvertFrom-Json
            }
            $capture=Get-Content -Raw -LiteralPath (Join-Path $evidence $captureName) | ConvertFrom-Json
            $observation=Get-Content -Raw -LiteralPath (Join-Path $evidence 'observation-a.json') | ConvertFrom-Json
        }
        $profile=Join-Path $base 'browser-profile'
        $server=Launch $env:POINTBREAK_NTFS_PRODUCT '__owned-inspect-v1' $true
        $serverErr=$server.StandardError.ReadToEndAsync()
        $bootstrap=@{version=1;repository=$repo;selection=@{requestId=('1'*64);enrollmentActor='actor:consumer-test'};host='127.0.0.1';port=0}
        $server.StandardInput.WriteLine(($bootstrap | ConvertTo-Json -Depth 6 -Compress))
        $server.StandardInput.Close()
        $startup=$server.StandardOutput.ReadLineAsync()
        Require ($startup.Wait(30000) -and $startup.Result) 'Inspector startup failed'
        $bound=$startup.Result | ConvertFrom-Json
        Require ($bound.host -ceq '127.0.0.1' -and $bound.port -gt 0 -and $bound.token) 'Unexpected Inspector binding'
        $origin='http://127.0.0.1:'+$bound.port
        $token=$bound.token
        $changes='/api/v2/changes?limit=100&order=change_id_asc'
        $before=Fetch ($origin+$changes) $token
        # The HTTP shell starts its data child asynchronously. Only the bare transport
        # starting response is eligible to be polled. Preserve the first response.
        Save 'first-response.json' $before
        $watch=[Diagnostics.Stopwatch]::StartNew()
        while ($before.status -eq 503 -and -not $before.body.PSObject.Properties['code'] -and $watch.Elapsed.TotalSeconds -lt 8) {
            Start-Sleep -Milliseconds 150
            $before=Fetch ($origin+$changes) $token
        }
        Save 'before-recovery.json' $before
        if ($advanceCase) {
            Require ($before.status -eq 503 -and $before.body.code -ceq 'projection_unstable' -and $before.body.retryable -eq $true) 'Expected the previous projection to refuse a current read'
            $priorPublications=@(Get-ChildItem -File -LiteralPath (Join-Path $store 'derived\publications'))
            $priorCount=if ($consolidationCase -or $ContinuityControl -ceq 'ObservationAdd') {2} else {1}
            Require ($priorPublications.Count -eq $priorCount) 'Unexpected publication count before explicit recovery'
            $priorHashes=@{}
            foreach ($publication in $priorPublications) { $priorHashes[$publication.FullName]=(Get-FileHash -LiteralPath $publication.FullName).Hash }
        } else {
            Require ($before.status -eq 503 -and $before.body.schema -ceq 'pointbreak.inspect-change-projection-error' -and $before.body.code -ceq 'projection_unstable' -and $before.body.retryable -eq $true -and $before.body.message -match 'projection absent; explicit rebuild required') 'Expected a retryable projection-absent response; see before-recovery.json'
            foreach ($path in @('derived','.pointbreak-derived','derived.rebuild.lock')) { Require (-not (Test-Path -LiteralPath (Join-Path $store $path))) 'Current read created recovery state' }
            Write-Output 'PASS before explicit recovery: HTTP 503 projection_unstable, projection absent'
        }
        if ($ContinuityControl -and $ContinuityControl -notin @('RecoverVolume','Replacement','Parallel','Consolidation','ObservationAdd')) {
            CheckContinuity $ContinuityControl
            $caseCompleted=$true
            return
        }
    }
    Require ($edge -and (Test-Path -LiteralPath $edge -PathType Leaf)) 'Bound Edge executable required'
    Require (-not (Test-Path -LiteralPath $profile)) 'Fresh browser profile required'
    $null=New-Item -ItemType Directory -Path $profile
    $browser=Launch $edge ('--headless=new --disable-background-networking --disable-sync --no-first-run --no-default-browser-check --window-size=1280,900 --remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --user-data-dir="'+$profile+'" about:blank') $false
    $browserOut=$browser.StandardOutput.ReadToEndAsync()
    $browserErr=$browser.StandardError.ReadToEndAsync()
    $portFile=Join-Path $profile 'DevToolsActivePort'
    $watch=[Diagnostics.Stopwatch]::StartNew()
    do { if((Test-Path -LiteralPath $portFile) -and (Get-Item $portFile).Length -gt 10){break}; Start-Sleep -Milliseconds 150 } while(-not $browser.HasExited -and $watch.Elapsed.TotalSeconds -lt 25)
    Require (Test-Path -LiteralPath $portFile) 'Browser startup did not expose its private local port'
    $debugPort=[int]([IO.File]::ReadAllLines($portFile)[0])
    $tabs=(Fetch ('http://127.0.0.1:'+$debugPort+'/json/list')).body
    $target=@($tabs | Where-Object { $_.type -ceq 'page' -and $_.url -ceq 'about:blank' })[0]
    $uri=[uri]$target.webSocketDebuggerUrl
    Require ($uri.Host -eq '127.0.0.1' -and $uri.Port -eq $debugPort) 'Unexpected browser test transport'
    $socket=[Net.WebSockets.ClientWebSocket]::new()
    $socket.Options.Proxy=$null
    $connect=[Threading.CancellationTokenSource]::new([TimeSpan]::FromSeconds(10))
    try { $null=$socket.ConnectAsync($uri,$connect.Token).GetAwaiter().GetResult() } finally { $connect.Dispose() }
    if ($BrowserProbe) {
        Require ((Evaluate 'document.location.href') -ceq 'about:blank') 'Browser probe document mismatch'
        Require ((DevTools 'Page.captureScreenshot' @{format='png'}).data.Length -gt 100) 'Browser probe screenshot failed'
        Write-Output 'READY Edge DOM and screenshot on a fresh blank profile'
    } else {
        $route='/#/changes/'+[uri]::EscapeDataString($capture.changeId)
        $recoverVolume=$ContinuityControl -ceq 'RecoverVolume'
        $publications=Join-Path $store 'derived\publications'
        $expectedPublications=if ($advanceCase) {$priorCount+1} else {1}
        $selection=$route
        $separator='?'
        if ($recoverVolume) {
            CheckContinuity 'RecoverVolume'
            $original=@(Get-ChildItem -File -LiteralPath $publications)[0]
            $originalHash=(Get-FileHash -LiteralPath $original.FullName).Hash
            $firstStamp=(Get-Content -Raw -LiteralPath (Join-Path $evidence 'exact-with-unrelated-activity.json') | ConvertFrom-Json).body.projectionStamp
            $expectedPublications=2
            $selection=$route+'/revisions/'+[uri]::EscapeDataString($capture.revision.revisionId)+'?artifactHash='+[uri]::EscapeDataString($capture.revision.objectArtifactContentHash)
            $separator='&'
        }
        $null=DevTools 'Page.navigate' @{url=($origin+$selection+$separator+'token='+[uri]::EscapeDataString($token))}

        WaitPage 'document.querySelector("#derived-access-retry")?.getBoundingClientRect().width > 0 && !document.querySelector("#derived-access-retry").disabled && !location.hash.includes("token=")' 'Recovery action unavailable'
        if ($recoverVolume) {
            Require ((Evaluate 'location.hash') -ceq $selection.Substring(1)) 'Selected Revision route was lost before recovery'
        } elseif ($advanceCase) {
            Require (@(Get-ChildItem -LiteralPath $publications -File).Count -eq $priorCount) 'Inspector published before explicit recovery'
        } else {
            Require (-not (Test-Path -LiteralPath (Join-Path $store 'derived'))) 'Inspector initialized the projection before the explicit action'
        }
        # Count the actual HTTP POST from the recovery button.
        $null=Evaluate @'
(() => {
  window.__ntfsRecovery = [];
  const original = window.fetch.bind(window);
  window.fetch = async (...args) => {
    const response = await original(...args);
    const request = args[0];
    if (new URL(request.url || request, location.href).pathname === '/api/derived-access/retry' &&
        (args[1]?.method || request.method || 'GET').toUpperCase() === 'POST') window.__ntfsRecovery.push(response.status);
    return response;
  };
  document.querySelector('#derived-access-retry').click();
  return true;
})()
'@
        WaitPage 'window.__ntfsRecovery?.length === 1' 'Explicit recovery did not return'
        $recoveryStatus=Evaluate 'window.__ntfsRecovery[0]'
        Require ($recoveryStatus -eq 200) ("Explicit recovery returned HTTP "+$recoveryStatus)
        $watch=[Diagnostics.Stopwatch]::StartNew()
        $publications=Join-Path $store 'derived\publications'
        do {
            if ((Test-Path -LiteralPath $publications) -and @(Get-ChildItem -File -LiteralPath $publications).Count -eq $expectedPublications) { break }
            Start-Sleep -Milliseconds 200
        } while ($watch.Elapsed.TotalSeconds -lt 90)
        Save 'recovery-status.json' (Fetch ($origin+'/api/derived-access/status') $token)
        $after=Fetch ($origin+$changes) $token
        Save 'after-recovery.json' $after
        Require ((Test-Path -LiteralPath $publications) -and @(Get-ChildItem -File -LiteralPath $publications).Count -eq $expectedPublications) 'Explicit recovery did not publish one generation; see inspector.stderr'
        Require ($after.status -eq 200) 'Published generation could not serve the Changes read; see after-recovery.json'
        $selected=@($after.body.changes | Where-Object { $_.changeId -ceq $capture.changeId })
        Require ($selected.Count -eq 1) 'Captured Change absent from recovered page'
        $refs=@($selected[0].currentRevisionRefs)
        $captures=@($capture)
        if ($parallelCase -or $consolidationCase) {
            $topology=if ($parallelCase) {'parallel_current'} else {'consolidation'}
            if ($parallelCase) { $captures=@($original,$capture) }
            Require ($selected[0].topology -ceq $topology) ('Expected Change topology '+$topology)
            $changeReply=Fetch ($origin+'/api/v2/changes/'+[uri]::EscapeDataString($capture.changeId)) $token
            Save ($ContinuityControl.ToLowerInvariant()+'-change.json') $changeReply
            Require ($changeReply.status -eq 200 -and $changeReply.body.schema -ceq 'pointbreak.review-change' -and $changeReply.body.summary.changeId -ceq $capture.changeId -and $after.body.projectionStamp -cmatch '^sha256:[0-9a-f]{64}$' -and $changeReply.body.projectionStamp -ceq $after.body.projectionStamp) 'Change detail differed from the recovered publication'
            if ($consolidationCase) { CheckConsolidationGraph $changeReply.body $original $peer $capture }
            else { CheckCurrentRefs @($changeReply.body.currentRevisionRefs) $captures }
        }
        CheckCurrentRefs $refs $captures
        $posts=Evaluate 'window.__ntfsRecovery.length'
        Require ($posts -eq 1) 'Expected one explicit recovery request'
        if ($recoverVolume) {
            Require ((Get-FileHash -LiteralPath $original.FullName).Hash -ceq $originalHash) 'Original publication changed'
            $new=@(Get-ChildItem -File -LiteralPath $publications | Where-Object { $_.Name -cne $original.Name })
            Require ($new.Count -eq 1) 'Expected exactly one new publication'
            $published=Get-Content -Raw -LiteralPath $new[0].FullName | ConvertFrom-Json
            Require ($after.body.projectionStamp -cne $firstStamp) 'Recovered read reused the older generation stamp'
            $exact=$origin+'/api/v2/changes/'+[uri]::EscapeDataString($capture.changeId)+'/revisions/'+[uri]::EscapeDataString($capture.revision.revisionId)+'?artifactHash='+[uri]::EscapeDataString($capture.revision.objectArtifactContentHash)
            $detail=Fetch $exact $token
            Save 'recovered-exact-detail.json' $detail
            if ($detail.status -ne 200) {
                throw ("Recovered exact detail HTTP " + $detail.status + " " + $detail.body.code + " " + $detail.body.message)
            }
            Require ($detail.body.projectionStamp -ceq $after.body.projectionStamp -and $detail.body.changeId -ceq $capture.changeId -and $detail.body.revision.revisionId -ceq $capture.revision.revisionId -and $detail.body.revision.objectArtifactContentHash -ceq $capture.revision.objectArtifactContentHash -and $detail.body.revisionCurrency -ceq 'current') 'Recovered exact detail did not match signed capture'
            $status=Fetch ($origin+'/api/derived-access/status') $token
            Save 'published-generation.json' $published
            Require ($status.body.generationId -ceq $published.generationId) 'Changes read did not use the new generation'
            $selectedKey=ConvertTo-Json -Compress -InputObject ($selection.Substring(1)+':'+$after.body.projectionStamp)
            $reading="location.hash === "+(ConvertTo-Json -Compress -InputObject $selection.Substring(1))+" && document.querySelector('#detail-body')?.dataset.changeReadingKey === "+$selectedKey
            WaitPage $reading 'Recovery did not restore the selected exact Revision'
            $null=Evaluate 'window.__beforeReload=true'
            $null=DevTools 'Page.reload'
            WaitPage ("!window.__beforeReload && "+$reading) 'Reload did not restore the exact Revision'
            $null=DevTools 'Page.navigate' @{url=($origin+$route)}
        }
        $null=DevTools 'Page.reload'
        $choices=@(ReadCurrentChoices $captures)
        $dom=@($choices | Where-Object { $_.revisionId -ceq $capture.revision.revisionId })[0]
        $photo=DevTools 'Page.captureScreenshot' @{format='png'}
        [IO.File]::WriteAllBytes((Join-Path $evidence 'inspector-current.png'),[Convert]::FromBase64String($photo.data))
        # Open the exact Revision through that same rendered control.
        OpenCurrentChoice $capture
        $key='#/changes/'+[uri]::EscapeDataString($capture.changeId)+'/revisions/'+[uri]::EscapeDataString($dom.revisionId)+'?artifactHash='+[uri]::EscapeDataString($dom.objectArtifactContentHash)+':'+$after.body.projectionStamp
        WaitPage ("document.querySelector('#detail-body')?.dataset.changeReadingKey === "+(ConvertTo-Json -InputObject $key -Compress)) 'Exact Revision view did not bind the captured artifact'
        if ($advanceCase) {
            foreach ($path in $priorHashes.Keys) { Require ((Get-FileHash -LiteralPath $path).Hash -ceq $priorHashes[$path]) 'Previous publication changed' }
            CheckAdvanceDetail $original $capture $observation $after.body.projectionStamp $ContinuityControl $peer $peerEvent
        }
        Save 'inspector-result.json' ([ordered]@{changeId=$dom.changeId;revisionId=$dom.revisionId;artifactHash=$dom.objectArtifactContentHash;currentChoices=$refs.Count;controls=$choices;label=$dom.label;beforeRecovery=@{httpStatus=$before.status;code=$before.body.code;message=$before.body.message};recoveryPosts=$posts;recoveryHttp=$recoveryStatus;projectionStamp=$after.body.projectionStamp})
        $caseCompleted=$true
        Write-Output 'PASS explicit recovery, rendered current Revision, and exact artifact'
    }
} catch {
    $errorMessage=$_.Exception.Message
    if ($token) { $errorMessage=$errorMessage.Replace($token,'[redacted]') }
    Write-Output ('HOLD '+$errorMessage)
    $global:LASTEXITCODE=2
    exit 2
} finally {
    if ($null -ne $socket) { $socket.Dispose() }
    try { StopTree $browser } finally { StopTree $server }
    if ($null -ne $server -and $server.HasExited -and $serverErr.Wait(2000)) {
        $diagnostic=$serverErr.Result
        if ($token) { $diagnostic=$diagnostic.Replace($token,'[redacted]') }
        [IO.File]::WriteAllText((Join-Path $evidence 'inspector.stderr'),$diagnostic,$utf8)
        if ($caseCompleted -and $ContinuityControl -in @('RecoverVolume','RecoverEvent')) {
            $expected=if ($ContinuityControl -ceq 'RecoverVolume') {'Complete'} else {'Changed'}
            $scans=@([regex]::Split($diagnostic,'(?m)(?=^NTFS recovery step 1 )') | Where-Object { $_ -match '^NTFS recovery step 1 ' })
            Require ($scans.Count -eq 2 -and $scans[1] -match ('(?m)^NTFS recovery step [2-4] .*result='+$expected)) ('Expected a second recovery with multi-step '+$expected+' in inspector.stderr')
        }
        if ($diagnostic -match '(?m)^owned Inspector rebuild failed: .+$') { Write-Output $matches[0] }
    }
    $http.Dispose()
}
exit 0
