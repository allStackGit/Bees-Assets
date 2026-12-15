'use strict';

// Dedicated controls for the loopback standalone Hub only. An OS service
// manager, not a browser session, owns process restarts.
(() => {
    const $=id=>document.getElementById(id);
    const panel=$('hub-local-service-controls');
    if(!panel)return;
    const message=$('hub-local-service-message');
    const coordinator=$('hub-local-restart-coordinator');
    const agent=$('hub-local-restart-agent');
    const refresh=$('hub-local-service-refresh');
    const tinyWorker=$('hub-local-tinybrains-worker');
    const tinyConnect=$('hub-local-tinybrains-connect');
    const tinyMessage=$('hub-local-tinybrains-message');
    const evaluatorRows=$('hub-local-evaluator-rows');
    const evaluatorSetup=$('hub-local-evaluator-setup');
    const evaluatorMini=$('hub-local-evaluator-mini-setup');
    const miniSource=$('hub-local-evaluator-mini-source');
    const evaluatorHistory=$('hub-local-evaluator-history-freeze');
    const historySource=$('hub-local-evaluator-history-source');
    const courierSetup=$('hub-local-courier-evaluator-setup');
    const evaluatorMessage=$('hub-local-evaluator-message');
    const evaluatorMaps=$('hub-local-evaluator-map-results');
    const remoteRows=$('hub-remote-evaluator-rows');
    const remoteMessage=$('hub-remote-evaluator-message');
    let state=null,busy=false;
    const selectedProject=()=>document.documentElement.dataset.hubSelectedProject||$('hub-project')?.value;
    const label=(name,service)=>{
        if(!service)return name+': unknown';
        if(!service.managed)return name+': '+(service.reason||'not managed');
        return name+': '+(service.active?'running':'stopped')+
            (service.pid?' (PID '+service.pid+')':'');
    };
    function evaluatorButton(title,action,id,disabled,project) {
        const control=document.createElement('button');
        control.type='button';
        control.textContent=title;
        control.disabled=disabled;
        control.addEventListener('click',()=>manageEvaluator(action,id,project));
        return control;
    }
    async function showMapResults(id) {
        if(!evaluatorMaps)return;
        evaluatorMaps.textContent='Loading '+id+' map results…';
        try {
            const response=await fetch('/api/hub/local-services/evaluator-maps?id='+
                encodeURIComponent(id));
            const report=await response.json();
            if(!response.ok)throw Error(report.error||'Map results unavailable.');
            if(!report.available) {
                evaluatorMaps.textContent=report.reason||'No matching map report yet.';
                return;
            }
            const lines=[
                report.suite_id+' · checkpoint '+report.checkpoint_sha256.slice(0,12)+
                    ' · '+report.successes+' wins / '+report.trials+' trials',
                'Board | Players | Games | Wins | Draws | Losses | Mean place | Top-half',
            ];
            for(const map of report.maps) {
                const mean=map.trials?(map.placement_sum/map.trials).toFixed(2):'—';
                const top=map.trials?(100*map.top_half/map.trials).toFixed(1)+'%':'—';
                lines.push([map.map,map.players,map.trials,map.win,map.draw,
                    map.loss,mean,top].join(' | '));
            }
            if(Array.isArray(report.opponents)&&report.opponents.length) {
                lines.push('', 'Mixed-opponent outcomes:',
                    'Opponent | Games present | Opponent seats | Whole-game wins | Draws | Losses | Pairwise higher | Tied | Lower');
                for(const opponent of report.opponents)
                    lines.push([opponent.id,opponent.games,opponent.seats,
                        opponent.win,opponent.draw,opponent.loss,
                        opponent.pair_win??'—',opponent.pair_draw??'—',
                        opponent.pair_loss??'—'].join(' | '));
                lines.push('Pairwise comparisons are correlated within a multiplayer match; they are not independent game wins.');
            }
            const pre=document.createElement('pre');
            pre.style.whiteSpace='pre';
            pre.style.maxHeight='420px';
            pre.style.overflow='auto';
            pre.textContent=lines.join('\n');
            evaluatorMaps.replaceChildren(pre);
        }catch(error) {
            evaluatorMaps.textContent='Map results: '+String(error.message||error);
        }
    }
    function evaluationQueue(item,open) {
        const queue=item.evaluation_queue;
        if(!queue||(!queue.total_jobs&&!queue.total_completed_jobs))return null;
        const details=document.createElement('details');
        details.dataset.evaluatorQueue=item.id;
        details.open=open;
        details.style.width='100%';
        const summary=document.createElement('summary');
        summary.textContent='Checkpoint queue · '+(queue.pending_count===null?
            'pending count not yet available':queue.pending_count+' pending at last poll')+
            ' · '+queue.total_jobs+' active/eligible experiment(s) · '+
            queue.total_completed_jobs+' other experiment(s) with archived results';
        details.append(summary);
        const note=document.createElement('p');
        note.className='muted';
        note.textContent=queue.observed_at?'Queue observed '+new Date(queue.observed_at).toLocaleString()+
            '. Saved checkpoints only; refreshed during match completion, at most once per minute. '+
            'An eligible checkpoint may be skipped if its bytes duplicate a previous evaluation.':
            (queue.issue||'Waiting for the evaluator to inspect retained checkpoints.');
        details.append(note);
        const table=document.createElement('table');
        const header=table.createTHead().insertRow();
        for(const title of ['Experiment','Training','Evaluation state','Pending checkpoints','Completed receipts','Recent results']) {
            const th=document.createElement('th');th.textContent=title;header.append(th);
        }
        const body=table.createTBody();
        const states={queued:'Queued',awaiting_archive:'Waiting for archive acknowledgement',
            publishing_receipt:'Publishing receipt',cadence_wait:'Waiting for configured time interval',
            waiting_checkpoint:'Waiting for next saved checkpoint',awaiting_poll:'Waiting for next poll',
            unavailable:'Queue unavailable'};
        const checkpointLabel=point=>point.final?'Final checkpoint'+
            (Number.isSafeInteger(point.steps_completed)?' (update '+point.steps_completed+')':''):
            Number.isSafeInteger(point.steps_completed)?'Update '+point.steps_completed:point.checkpoint;
        const percent=value=>Number.isFinite(value)?(100*value).toFixed(2)+'%':'—';
        for(const job of [...queue.jobs,...queue.completed_jobs]) {
            const row=body.insertRow();
            const active=job.activity;
            let timing='';
            if(active) {
                const seconds=Math.max(0,(Date.now()-Date.parse(active.started_at))/1000);
                if(Number.isFinite(seconds)) {
                    timing=' · '+Math.floor(seconds/60)+' min elapsed';
                    if(active.completed>=5&&active.completed<active.total) {
                        const remaining=seconds*(active.total-active.completed)/active.completed;
                        timing+=' · ~'+Math.max(1,Math.ceil(remaining/60))+' min remaining at current rate';
                    }
                }
            }
            const state=active?'Evaluating '+(Number.isSafeInteger(active.steps_completed)?
                'update '+active.steps_completed:'checkpoint '+active.checkpoint_sha256.slice(0,10))+
                ' · '+active.backend+' · '+active.completed+'/'+active.total+' games'+timing:
                job.eligible?states[job.queue_state]||'Awaiting evaluator':
                    'No currently eligible work';
            const checkpointList=job.checkpoints?.map(checkpointLabel)||[];
            const pending=job.pending_count===null||job.pending_count===undefined?
                (job.eligible?'Not yet observed':'—'):
                job.pending_count+(checkpointList.length?': '+checkpointList.join(', '):'')+
                (job.pending_count>checkpointList.length?' · '+(job.pending_count-checkpointList.length)+' more':'');
            for(const value of [job.job_name,job.training_status,
                state+(job.queue_reason?' · '+job.queue_reason:''),
                pending,job.archive_issue?'Unavailable':job.completed_count??'—'])
                row.insertCell().textContent=String(value);
            const results=row.insertCell();
            const recent=job.recent||[];
            if(!recent.length)results.textContent='No archived results';
            for(const receipt of recent) {
                const entry=document.createElement('div');
                entry.textContent=(receipt.final?'Final':'Update '+(receipt.steps_completed??'unknown'))+
                    ' · '+receipt.successes+'/'+receipt.trials+' wins ('+
                    percent(receipt.trials?receipt.successes/receipt.trials:null)+')'+
                    (Number.isFinite(receipt.score_rate)?' · adjusted '+percent(receipt.score_rate):'')+
                    ' · '+new Date(receipt.evaluated_at).toLocaleString();
                if(recent.some(other=>other.suite_id!==receipt.suite_id))
                    entry.title=receipt.suite_id;
                results.append(entry);
            }
        }
        const wrapper=document.createElement('div');
        wrapper.className='tablewrap hub-table';
        wrapper.append(table);details.append(wrapper);
        if(queue.total_jobs>queue.jobs.length||queue.total_completed_jobs>queue.completed_jobs.length) {
            const more=document.createElement('p');more.className='muted';
            more.textContent='Showing '+queue.jobs.length+' current and '+queue.completed_jobs.length+
                ' recent other experiments. Full checkpoint results remain in Compare.';
            details.append(more);
        }
        return details;
    }
    function evaluatorTitle(item,info) {
        return item.project==='courier'?'Courier survival':
                item.id==='nano'?'TinyBrains Nano (separate cadence)':
                    item.id==='micro'?'TinyBrains Micro (separate cadence)':
                        item.id==='mini'?'TinyBrains vs Frozen Mini (Batch 128)':
                        item.id==='nano-season'?'TinyBrains Nano · all 76 season maps (2/4/6 players)':
                        item.id==='micro-season'?'TinyBrains Micro · all 76 season maps (2/4/6 players)':
                        item.id==='mini-season'?'TinyBrains Frozen Mini · all 76 season maps (2/4/6 players)':
                        item.id.startsWith('history-')?'TinyBrains Frozen checkpoint '+item.id.slice(-10)+' · all 76 maps':
                        item.id.startsWith('mix-')?('TinyBrains Mixed · '+(
                            info.custom_library?.templates?.find(t=>t.suite_id===item.suite_id)?.name||
                            item.suite_id)):
                            'TinyBrains Nano + Micro (same checkpoint)';
    }
    function renderEvaluators(info) {
        if(!evaluatorRows||!evaluatorSetup)return;
        const openQueues=new Set([...evaluatorRows.querySelectorAll('details[data-evaluator-queue][open]')]
            .map(details=>details.dataset.evaluatorQueue));
        const knownQueues=new Set([...evaluatorRows.querySelectorAll('details[data-evaluator-queue]')]
            .map(details=>details.dataset.evaluatorQueue));
        evaluatorRows.replaceChildren();
        // Existing unit installations may require launcher or timer
        // reconciliation after a software update, even when all are managed.
        evaluatorSetup.disabled=busy||!info?.tinybrains_available;
        const candidates=info?.mini_candidates||[];
        if(miniSource) {
            const previous=miniSource.value;
            miniSource.replaceChildren();
            for(const entry of candidates) {
                const option=document.createElement('option');
                option.value=entry.id;
                option.textContent='Batch 128 · '+entry.updates+
                    ' updates · '+entry.id.slice(0,12);
                miniSource.append(option);
            }
            if(candidates.some(entry=>entry.id===previous))
                miniSource.value=previous;
            miniSource.disabled=busy||!candidates.length;
        }
        if(historySource) {
            const previous=historySource.value;
            const historical=info?.historical_candidates||[];
            historySource.replaceChildren();
            for(const item of historical) {
                const option=document.createElement('option');
                option.value=item.id;
                option.textContent=(item.batch_size===null?'Batch unknown':'Batch '+item.batch_size)+
                    ' · '+item.updates+' updates · '+item.id.slice(0,12);
                historySource.append(option);
            }
            if(historical.some(item=>item.id===previous))
                historySource.value=previous;
            historySource.disabled=busy||!historical.length;
            if(evaluatorHistory)evaluatorHistory.disabled=busy||
                !info?.tinybrains_available||!historical.length;
        }
        if(evaluatorMini)evaluatorMini.disabled=busy||
            !info?.tinybrains_available||!candidates.length||
            info.entries?.some(item=>item.project==='tinybrains'&&
                item.id==='mini'&&item.installed&&item.managed);
        // Setup also reapproves a new immutable suite when Courier's
        // environment or evaluator runtime changes; keep it available.
        if(courierSetup)courierSetup.disabled=busy||!info?.courier_available;
        if(selectedProject()==='bees_native') {
            const heading=document.createElement('strong');
            heading.textContent='Independent Bees evaluations';
            evaluatorRows.append(heading);
            // The library owns historical listings; this panel only shows
            // current local evaluator work and scheduler diagnostics.
            const work=(info?.bees_work||[]).filter(job=>job.local_owner!==false&&
                job.local_owner!==null&&(job.lease_id||job.checkpoint_work_pending||
                job.history_pending||job.failure_pending||job.inventory?.pending||
                job.inventory?.queued_count));
            for(const job of work) {
                const line=document.createElement('p');
                const status=job.lease_id
                    ?'Evaluator capacity reserved · '+job.workers+' workers · '+job.cpus+' CPUs'
                    :job.inventory?.pending?'Checkpoint pending'
                    :job.checkpoint_work_pending||job.inventory?.queued_count?'Checkpoint evaluation queued'
                    :job.history_pending||job.failure_pending?'Awaiting receipt archive'
                    :['running','start_requested','launch_requested'].includes(job.status)
                        ?'Waiting for checkpoints':'Awaiting evaluator status';
                line.textContent=job.name+' · '+job.job_id.slice(0,8)+' · '+status+
                    (job.issue?' · '+job.issue:'');
                evaluatorRows.append(line);
            }
            for(const issue of info?.automatic_schedule_issues?.bees_native||[]) {
                const line=document.createElement('p');
                line.setAttribute('role','status');
                line.textContent=issue;
                evaluatorRows.append(line);
            }
            if(!work.length) {
                const line=document.createElement('p');
                line.textContent=info?.bees_available
                    ?'No active or reported pending Bees evaluation work.'
                    :'No enrolled local Bees evaluator owner is available.';
                evaluatorRows.append(line);
            }
            return;
        }
        if(!info?.available) {
            evaluatorMessage.textContent=[info?.tinybrains_reason,info?.courier_reason]
                .filter(Boolean).join('; ')||'Local evaluation services are unavailable.';
            return;
        }
        for(const item of (info.entries||[]).filter(item=>item.project===selectedProject())) {
            const line=document.createElement('div');
            line.className='hub-controls';
            const title=document.createElement('strong');
            title.textContent=evaluatorTitle(item,info);
            const status=document.createElement('span');
            status.textContent=!item.installed?(item.reason||'Not installed'):
                !item.managed?'Not ready: '+(item.reason||'unmanaged service'):
                    (item.active?'Schedule active':'Schedule stopped')+
                    (item.project==='tinybrains'
                        ?item.evaluation_activity
                            ?' · Evaluating '+item.evaluation_activity.job_name+
                                ' · checkpoint '+item.evaluation_activity.checkpoint_sha256.slice(0,10)+
                                ' · '+item.evaluation_activity.backend+' · '+
                                item.evaluation_activity.completed+'/'+item.evaluation_activity.total+' games'
                            :item.running?' · Checking for work / preparing checkpoint':
                                item.eligible_jobs===0?' · No eligible jobs':
                                Number.isSafeInteger(item.eligible_jobs)
                                    ?' · '+item.eligible_jobs+' eligible job(s)':''
                        :item.running?' · evaluation running':'')+
                    (item.last_result&&item.last_result!=='success'
                        ?' · last result: '+item.last_result:'')+
                    (item.last_error?' · '+item.last_error:'');
            const expensive=item.project==='tinybrains'&&
                (item.id.endsWith('-season')||item.id.startsWith('history-')||item.id.startsWith('mix-'));
            const admissionBlocked=expensive&&
                !info.evaluation_capacity?.ready;
            if(admissionBlocked&&!item.running)
                status.textContent+=' · Admission deferred: '+
                    (info.evaluation_capacity?.reason||'local resource capacity unavailable');
            const automaticIssue=(info.automatic_schedule_issues?.[item.project]||[])
                .find(issue=>item.suite_id&&issue.startsWith(item.suite_id+': '));
            if(automaticIssue&&!item.active)
                status.textContent+=' · Automatic activation: '+automaticIssue.slice(item.suite_id.length+2);
            line.append(title,status);
            if(item.managed&&item.project==='tinybrains'&&
                (item.id.endsWith('-season')||item.id.startsWith('history-')||item.id.startsWith('mix-'))) {
                const details=document.createElement('button');
                details.type='button';
                details.textContent='Map results';
                details.disabled=busy;
                details.addEventListener('click',()=>showMapResults(item.id));
                line.append(details);
            }
            if(item.managed) {
                line.append(
                    evaluatorButton('Start','start',item.id,busy||item.active||admissionBlocked,item.project),
                    evaluatorButton('Restart','restart',item.id,busy||admissionBlocked,item.project),
                    evaluatorButton('Run now','run',item.id,busy||item.running||admissionBlocked,item.project),
                    evaluatorButton('Stop','stop',item.id,busy||!item.active,item.project)
                );
                if(item.project==='tinybrains'&&
                    ['nano','micro'].includes(item.id))line.append(
                    evaluatorButton('Refresh suite','refresh',item.id,
                        busy||item.running,item.project));
            }
            if(item.project==='tinybrains')
                line.append(evaluatorButton('Delete','delete-scheduler',item.id,
                    busy||item.running,item.project));
            evaluatorRows.append(line);
            if(item.project==='tinybrains') {
                const queue=evaluationQueue(item,openQueues.has(item.id)||
                    !knownQueues.has(item.id)&&Boolean(item.eligible_jobs));
                if(queue)evaluatorRows.append(queue);
            }
        }
        if(selectedProject()==='tinybrains'&&info.retired_entries?.length) {
            const restore=document.createElement('details');
            restore.open=evaluatorRows.dataset.restoreOpen==='true';
            restore.addEventListener('toggle',()=>{evaluatorRows.dataset.restoreOpen=String(restore.open);});
            const heading=document.createElement('summary');
            heading.textContent='Restore removed evaluation suites ('+info.retired_entries.length+')';
            restore.append(heading);
            for(const item of info.retired_entries) {
                const row=document.createElement('div');
                row.className='hub-controls';
                row.append(document.createTextNode(evaluatorTitle({...item,project:'tinybrains'},info)),
                    evaluatorButton('Restore','restore-scheduler',item.id,busy||!info.tinybrains_available,'tinybrains'));
                restore.append(row);
            }
            evaluatorRows.append(restore);
        }
    }
    function renderRemoteEvaluators(info) {
        if(!remoteRows)return;
        remoteRows.replaceChildren();
        const machines=info?.machines||[];
        const actions=info?.actions||[];
        if(!machines.length) {
            const empty=document.createElement('p');
            empty.textContent='No remote evaluator service has been reported by an enrolled agent.';
            remoteRows.append(empty);
            return;
        }
        for(const machine of machines) {
            const heading=document.createElement('p');
            const title=document.createElement('strong');
            title.textContent=(machine.name||machine.id)+' ('+machine.id+')';
            heading.append(title,document.createTextNode(' · '+machine.status+
                (machine.issue?' · '+machine.issue:'')));
            remoteRows.append(heading);
            if(machine.platform==='linux'&&machine.status==='connected') {
                const last=actions.filter(item=>
                    item.machine_id===machine.id&&item.unit==='@agent').at(-1);
                const unresolved=last&&
                    ['pending','dispatched','awaiting_restart','unverified'].includes(last.status);
                const controls=document.createElement('div');
                controls.className='hub-controls';
                const detail=document.createElement('span');
                detail.textContent='Machine agent'+(machine.native_restart_blocked
                    ?' · native jobs need reconciliation first':'')+
                    (last?' · '+last.status+(last.reason?' ('+last.reason+')':''):'');
                controls.append(detail,evaluatorButtonRemote('Restart remote agent',
                    'restart-agent',machine.id,'@agent',
                    busy||machine.native_restart_blocked||Boolean(unresolved)));
                if(unresolved) {
                    const review=document.createElement('button');
                    review.type='button';
                    review.textContent=last.status==='pending'?'Cancel pending':'Mark reviewed';
                    review.disabled=busy||
                        (last.status!=='pending'&&
                            Date.now()-Date.parse(last.dispatched_at||'')<120000);
                    review.addEventListener('click',()=>reconcileRemote(last));
                    controls.append(review);
                }
                remoteRows.append(controls);
                for(const project of (machine.installed_projects||[]).filter(id=>id===selectedProject())) {
                    const previous=actions.filter(item=>
                        item.machine_id===machine.id&&
                        item.unit==='@setup:'+project).at(-1);
                    const unresolved=actions.some(item=>
                        item.machine_id===machine.id&&item.project===project&&
                        ['pending','dispatched','unverified'].includes(item.status));
                    const line=document.createElement('div');
                    line.className='hub-controls';
                    const title=document.createElement('span');
                    title.textContent=project+' setup'+(previous
                        ?' · '+previous.status+(previous.reason
                            ?' ('+previous.reason+')':''):'');
                    line.append(title,evaluatorButtonRemote(
                        project==='courier'?'Set up / reapprove Courier':'Set up TinyBrains',
                        'setup',machine.id,'@setup:'+project,busy||unresolved));
                    if(previous&&['pending','dispatched','unverified'].includes(previous.status)) {
                        const review=document.createElement('button');
                        review.type='button';
                        review.textContent=previous.status==='pending'
                            ?'Cancel pending':'Mark reviewed';
                        review.disabled=busy||
                            (previous.status==='dispatched'&&
                                Date.now()-Date.parse(previous.dispatched_at||'')<120000);
                        review.addEventListener('click',()=>reconcileRemote(previous));
                        line.append(review);
                    }
                    remoteRows.append(line);
                }
            }
            for(const service of (machine.services||[]).filter(service=>service.project===selectedProject())) {
                const line=document.createElement('div');
                line.className='hub-controls';
                const prior=actions.filter(item=>
                    item.machine_id===machine.id&&item.unit===service.unit).at(-1);
                const unresolved=actions.some(item=>
                    item.machine_id===machine.id&&item.project===service.project&&
                    ['pending','dispatched','unverified'].includes(item.status));
                const detail=document.createElement('span');
                detail.textContent=service.project+' · '+service.unit+' · '+
                    (service.executor==='systemd-user'
                        ?'schedule '+service.scheduler_state
                        :'service '+service.service_state)+
                    (service.last_result==='failed'?' · previous evaluation failed':'')+
                    (prior?' · '+prior.action+' '+prior.status+
                        (prior.reason?' ('+prior.reason+')':''):'');
                line.append(detail);
                const allowed=machine.status==='connected'&&!busy&&!unresolved;
                if(service.executor==='systemd-user') {
                    line.append(
                        evaluatorButtonRemote('Start','start',machine.id,service.unit,
                            !allowed||service.scheduler_state==='active'),
                        evaluatorButtonRemote('Stop','stop',machine.id,service.unit,
                            !allowed||service.scheduler_state!=='active'),
                        evaluatorButtonRemote('Restart','restart',machine.id,service.unit,!allowed),
                        evaluatorButtonRemote('Run now','run',machine.id,service.unit,
                            !allowed||service.service_state==='running')
                    );
                    if(service.project==='tinybrains'&&
                        /-evaluator-(nano|micro)\.service$/.test(service.unit))
                        line.append(evaluatorButtonRemote('Refresh suite','refresh',
                            machine.id,service.unit,
                            !allowed||service.service_state==='running'));
                }else if(service.executor==='windows-service') {
                    line.append(
                        evaluatorButtonRemote('Start','start',machine.id,service.unit,
                            !allowed||service.service_state==='running'),
                        evaluatorButtonRemote('Stop','stop',machine.id,service.unit,
                            !allowed||service.service_state!=='running')
                    );
                }
                if(prior&&['pending','dispatched','unverified'].includes(prior.status)) {
                    const button=document.createElement('button');
                    button.type='button';
                    button.textContent=prior.status==='pending'?'Cancel pending action':'Mark reviewed';
                    const eligible=prior.status!=='dispatched'||
                        Date.now()-Date.parse(prior.dispatched_at||'')>=120000;
                    button.disabled=busy||!eligible||
                        (prior.status!=='pending'&&machine.status!=='connected');
                    button.addEventListener('click',()=>reconcileRemote(prior));
                    line.append(button);
                }
                remoteRows.append(line);
            }
        }
    }
    function evaluatorButtonRemote(title,action,machine,unit,disabled) {
        const button=document.createElement('button');
        button.type='button';
        button.textContent=title;
        button.disabled=disabled;
        button.addEventListener('click',()=>manageRemoteEvaluator(machine,unit,action));
        return button;
    }
    async function manageRemoteEvaluator(machine_id,unit,action) {
        const warning=action==='restart-agent'
            ?'Restart the enrolled remote agent only after local native jobs are idle? '+
                'Its own user-systemd service must be confirmed, and the restart is '+
                'requested only after the Hub accepts the one-use preflight receipt.'
            :'Request '+action+' for evaluator '+unit+' on '+machine_id+
                '? The enrolled agent verifies fixed local paths and approvals. '+
                'Installed suites are advertised on the agent’s next heartbeat without a restart.';
        if(busy||!confirm(warning+' No action is automatically replayed.'))return;
        busy=true;
        try {
            const result=await fetch('/api/hub/local-services/remote-evaluator',{
                method:'POST',headers:{'Content-Type':'application/json'},
                body:JSON.stringify({machine_id,unit,action,confirm_action:true}),
            });
            const data=await result.json();
            if(!result.ok)throw Error(data.error||'Remote evaluator action refused.');
            remoteMessage.textContent='Queued '+action+' for '+machine_id+
                ' (operation '+data.id+'). Refresh to see its confirmed outcome.';
        }catch(error){remoteMessage.textContent='Remote evaluator: '+error.message;}
        finally {busy=false;await update();}
    }
    async function reconcileRemote(prior) {
        if(busy||!confirm(prior.status==='pending'
            ?'Cancel this evaluator action before it is dispatched?'
            :'I have inspected the current remote evaluator service state. Mark this operation reviewed WITHOUT replaying it?'))return;
        busy=true;
        try {
            const result=await fetch('/api/hub/local-services/remote-evaluator/reconcile',{
                method:'POST',headers:{'Content-Type':'application/json'},
                body:JSON.stringify({id:prior.id,confirm_reconcile:true}),
            });
            const data=await result.json();
            if(!result.ok)throw Error(data.error||'Evaluator reconciliation refused.');
            remoteMessage.textContent='Operation '+data.id+' marked '+data.status+
                '; no remote command was replayed.';
        }catch(error){remoteMessage.textContent='Reconciliation: '+error.message;}
        finally {busy=false;await update();}
    }
    async function manageEvaluator(action,id,project='tinybrains') {
        if(busy)return;
        const message=action==='setup-mini'
            ?'Freeze the selected finished Batch-128 PPO checkpoint as a new Mini-class evaluation opponent? Its exported weights and suite seeds remain immutable. This does not change training.'
            :action==='freeze-history'
            ?'Freeze this completed TinyBrains checkpoint into a new SHA-pinned historical opponent and 76-map evaluation suite? The service will be installed but not started. Existing models and training are unchanged.'
            :action==='setup'
            ?(project==='courier'
                ?'Set up the approved Courier survival evaluator using the installed local environment? The suite is pinned to the current environment file. A local agent restart is needed to advertise it.'
                :'Set up TinyBrains evaluators? The Hub preserves existing frozen Nano/Micro/Mini suites, adds 76-map season-wide benchmarks for 2/4/6 players and installs their separate timers without activating them. Full-season evaluations use significant CPU, so select Start or Run now for each new suite. This does not start or stop training.')
            :action==='refresh'
                ?'Create a new immutable '+id+' evaluation suite pinned to the installed runtime and replace its local schedule? Old suite files and receipts are preserved. Restart the local agent afterward.'
            :action==='delete-scheduler'
                ?'Delete this evaluation scheduler? Unfinished experiments that require it block deletion. Historical results and frozen definitions remain available, and the scheduler can be restored.'
            :action==='restore-scheduler'
                ?'Restore this evaluation scheduler to the available list? This does not start its timer.'
            :action==='stop'
                ?'Stop the '+id+' evaluation schedule? An evaluation already running may finish.'
                :action==='run'
                    ?'Request a '+id+' evaluation immediately if an eligible checkpoint exists?'
                    :action.charAt(0).toUpperCase()+action.slice(1)+
                        ' the '+id+' evaluation schedule?';
        if(!confirm(message))return;
        busy=true;
        if(evaluatorSetup)evaluatorSetup.disabled=true;
        if(evaluatorMini)evaluatorMini.disabled=true;
        if(evaluatorHistory)evaluatorHistory.disabled=true;
        if(courierSetup)courierSetup.disabled=true;
        try {
            const response=await fetch('/api/hub/local-services/evaluators',{
                method:'POST',
                headers:{'Content-Type':'application/json'},
                body:JSON.stringify({
                    action,project,...(id?{id}:{}),
                    ...(action==='setup-mini'&&miniSource
                        ?{source_job_id:miniSource.value}:{})
                    ,...(action==='freeze-history'&&historySource
                        ?{source_job_id:historySource.value}:{}),
                    confirm_action:true,
                }),
            });
            const result=await response.json();
            if(!response.ok)throw Error(result.error||'Evaluator action was rejected.');
            evaluatorMessage.textContent=result.message||'Evaluator action accepted.';
        }catch(error) {
            evaluatorMessage.textContent='Evaluator action failed: '+error.message;
        }finally {
            busy=false;
            await update();
        }
    }
    let statusRequests=0,statusSequence=0,statusAppliedSequence=0;
    async function update() {
        statusRequests++;
        const sequence=++statusSequence;
        try {
            const response=await fetch('/api/hub/local-services',{
                cache:'no-store',signal:AbortSignal.timeout(60000),
            });
            const data=await response.json();
            if(!response.ok)throw Error(data.error||'Service status unavailable.');
            if(sequence<statusAppliedSequence)return;
            statusAppliedSequence=sequence;
            state=data;
            renderEvaluators(data.evaluators);
            renderRemoteEvaluators(data.remote_evaluators);
            document.dispatchEvent(new CustomEvent('hub-local-services-status',{detail:data}));
            const workerOptions=(data.tinybrains_collectors||[]);
            if(tinyWorker) {
                const former=tinyWorker.value;
                tinyWorker.replaceChildren(...workerOptions.map(worker=>
                    new Option(worker.name+' ('+worker.machine_id+')'+
                        (worker.ready?' · 2 listeners ready':' · '+worker.reason),
                        worker.machine_id)));
                if(workerOptions.some(worker=>worker.machine_id===former))
                    tinyWorker.value=former;
            }
            const selectedWorker=workerOptions.find(worker=>
                worker.machine_id===tinyWorker?.value);
            if(tinyConnect)tinyConnect.disabled=busy||
                !selectedWorker?.ready||!data.agent.managed||
                (data.agent_active_jobs??data.active_jobs)>0;
            const blocked=data.active_jobs>0;
            const localBlocked=(data.agent_active_jobs??data.active_jobs)>0;
            coordinator.disabled=busy||blocked||!data.coordinator.managed;
            agent.disabled=busy||localBlocked||!data.agent.managed;
            const unavailable=[
                !data.evaluators?.tinybrains_available
                    ?'TinyBrains: '+(data.evaluators?.tinybrains_reason||'unavailable'):null,
                !data.evaluators?.courier_available
                    ?'Courier: '+(data.evaluators?.courier_reason||'unavailable'):null,
            ].filter(Boolean);
            message.textContent=label('Coordinator',data.coordinator)+'; '+
                label('Local agent',data.agent)+'.'+
                (blocked?' Coordinator restart disabled while '+data.active_jobs+
                    ' native job(s) are active or unverified.':'')+
                (data.agent_restart_scope==='local'
                    ?(localBlocked?' Local agent restart disabled while '+
                        data.agent_active_jobs+' local job(s) are active or unverified.':
                        ' Local agent restart is available independently of remote jobs.')
                    :(blocked?' Local agent restart also requires all jobs to be idle because its machine identity was not verified.':''))+
                (unavailable.length?' Evaluator readiness — '+unavailable.join('; ')+'.':'');
        }catch(error){
            if(sequence<statusAppliedSequence)return;
            statusAppliedSequence=sequence;
            state=null;
            document.dispatchEvent(new CustomEvent('hub-local-services-status-unavailable'));
            if(evaluatorSetup)evaluatorSetup.disabled=true;
            if(courierSetup)courierSetup.disabled=true;
            coordinator.disabled=true;
            agent.disabled=true;
            if(tinyConnect)tinyConnect.disabled=true;
            message.textContent='Could not reach coordinator: '+error.message;
        }finally{statusRequests--;}
    }
    async function restart(service) {
        if(!state||busy||!state[service]?.managed)return;
        if(!confirm('Restart the '+(service==='coordinator'?'local coordinator':
            'local machine agent')+'? This temporarily interrupts its Hub connection. '+
            (service==='agent'&&state.agent_restart_scope==='local'
                ?' Native jobs on this machine must be stopped or reconciled first.'
                :' Native jobs must be stopped or reconciled first.')))return;
        busy=true;
        coordinator.disabled=true;
        agent.disabled=true;
        try {
            const response=await fetch('/api/hub/local-services/restart',{
                method:'POST',
                headers:{'Content-Type':'application/json'},
                body:JSON.stringify({service,confirm_restart:true}),
            });
            const data=await response.json();
            if(!response.ok)throw Error(data.error||'Restart request rejected.');
            message.textContent=data.message+
                ' Status may briefly be unavailable; refresh after reconnection.';
            setTimeout(update,3000);
            setTimeout(update,9000);
        }catch(error){
            message.textContent='Restart not requested: '+error.message;
        }finally{
            busy=false;
        }
    }
    async function connectTinyBrains() {
        if(!state||busy||!tinyWorker?.value||!tinyConnect||
            tinyConnect.disabled)return;
        const selected=(state.tinybrains_collectors||[])
            .find(item=>item.machine_id===tinyWorker.value&&item.ready);
        if(!selected||!confirm('Approve the two authenticated TinyBrains listeners on '+
            selected.machine_id+' for Halifax learning, update its private agent configuration and restart ONLY the local agent? '+
            'Native jobs on Halifax must be idle; this does not start training.'))return;
        busy=true;tinyConnect.disabled=true;
        try{
            const response=await fetch('/api/hub/local-services/tinybrains-collectors',{
                method:'POST',headers:{'Content-Type':'application/json'},
                body:JSON.stringify({machine_id:selected.machine_id,confirm_connect:true}),
            });
            const data=await response.json();
            if(!response.ok)throw Error(data.error||'Collector configuration was rejected.');
            tinyMessage.textContent=data.message+
                (data.restart_requested?' Local agent restart requested.':'');
            setTimeout(update,3000);setTimeout(update,9000);
        }catch(error){tinyMessage.textContent='Collector setup: '+error.message;}
        finally{busy=false;await update();}
    }
    if(tinyConnect)tinyConnect.addEventListener('click',connectTinyBrains);
    if(evaluatorSetup)evaluatorSetup.addEventListener('click',()=>manageEvaluator('setup'));
    if(evaluatorMini)evaluatorMini.addEventListener('click',()=>manageEvaluator('setup-mini'));
    if(evaluatorHistory)evaluatorHistory.addEventListener('click',()=>manageEvaluator('freeze-history'));
    if(courierSetup)courierSetup.addEventListener('click',()=>manageEvaluator('setup',undefined,'courier'));
    refresh.addEventListener('click',update);
    $('hub-project')?.addEventListener('change',()=>{if(!busy)update();});
    // The coordinator may accept its first agent capability heartbeat after
    // this panel renders (or after the 3s/9s restart checks). Reconcile the
    // observed readiness without requiring a manual browser refresh.
    setInterval(()=>{if(!busy&&!statusRequests&&document.visibilityState!=='hidden')update();},15000);
    coordinator.addEventListener('click',()=>restart('coordinator'));
    agent.addEventListener('click',()=>restart('agent'));
    update();
})();
