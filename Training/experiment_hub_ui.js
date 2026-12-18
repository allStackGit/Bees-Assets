'use strict';

// Browser-only Hub navigation and draft tools. The existing Bees renderer and
// queue remain separate, including their existing live-run ownership rules.
function trainingFormPayload() {
    const $ = id => document.getElementById(id);
    return {
        name:$('name').value, group:$('group').value,
        max_steps:Number($('steps').value),
        scenario_seed:$('scenario-seed').value.trim()===''?null:Number($('scenario-seed').value),
        unlimited_steps:$('unlimited-steps').checked,
        max_minutes:$('minutes').value.trim()===''?null:Number($('minutes').value),
        stall_minutes:$('stall').value.trim()===''?null:Number($('stall').value),
        env_args:$('args').value.split('\n').map(s=>s.trim()).filter(Boolean),
        stage_name:$('stage-name').value,
        target_timeout_pct:$('stage-target').value.trim()||null,
        stages:[...$('stage-rows').children].map(row=>({
            name:row.querySelector('.stage-name').value,
            steps:Number(row.querySelector('.stage-steps').value),
            target_timeout_pct:row.querySelector('.stage-target').value.trim()||null,
            env_args:row.querySelector('.stage-args').value.split('\n').map(s=>s.trim()).filter(Boolean),
        })),
        evaluation_mode:$('evaluation-mode').value,
        benchmark_target:$('benchmark-target-enabled').checked?{
            min_win_rate_pct:Number($('benchmark-target-wins').value),
            max_timeout_rate_pct:Number($('benchmark-target-timeouts').value),
            min_matches:Number($('benchmark-target-matches').value),
            consecutive_passes:Number($('benchmark-target-passes').value),
        }:null,
        reserve_heldout:$('reserve-heldout').checked,
        metric_selection:[...$('bees-training-metrics').selectedOptions].map(o=>o.value),
        replicates:(typeof editingId === 'undefined' || !editingId) && $('replicate-enabled').checked
            ?Number($('replicate-count').value):1,
        trainer:{
            hyperparameters:Object.fromEntries(
                ['beta','lambd','learning_rate','batch_size','buffer_size','num_epoch']
                    .map(k=>[k,Number($('trainer-'+k).value)])),
            network_settings:{
                num_layers:Number($('trainer-num_layers').value),
                normalize:$('trainer-normalize').value==='true',
            },
            seed:Number($('trainer-seed').value),
        },
    };
}

// Compare exports remain observational, not benchmark or qualification
// evidence. Keep transformations independent of browser state.
function hubComparisonTerminal(job) {
    return ['finished','failed','stopped','completed','ended_early'].includes(job.status);
}
function hubComparisonEvaluation(job) {
    const final=Object.values(hubFinalEvaluationCohort(job)||{})[0];
    if(final)return final;
    if(job.evaluation_stop?.all_of)return job.evaluation_stop_evidence?.all_of?.[0]||
        Object.values(job.evaluation_candidates?.[0]?.receipts||{})[0]||null;
    return job.evaluation_stop_evidence||job.last_evaluation||null;
}
function hubFinalEvaluationCohort(job) {
    return job.checkpoint_model_sha256?job.evaluation_candidates?.find(cohort=>
        cohort.checkpoint_sha256===job.checkpoint_model_sha256)?.receipts:null;
}
// Observational lookup only. Use the highest *evaluated checkpoint update*
// for each exact configured suite, not the last heartbeat or append order.
// A cached candidate can supply a temporary fallback, but never an
// authorization to stop, rank or continue a model.
function hubLatestEvaluatedReceipt(job,rule,rows) {
    if(!rule)return null;
    const pinned=rule.suite_sha256||
        job.evaluation_suite_definitions?.[rule.suite_id];
    let latest=null;
    for(const row of rows||[]) {
        if(!row||row.suite_id!==rule.suite_id||
            pinned&&row.suite_sha256!==pinned||
            !Number.isSafeInteger(row.trials)||row.trials<1||
            !Number.isSafeInteger(row.successes)||row.successes<0||
            row.successes>row.trials)continue;
        const update=Number.isSafeInteger(row.steps_completed)
            ?row.steps_completed:-1;
        const previous=Number.isSafeInteger(latest?.steps_completed)
            ?latest.steps_completed:-1;
        if(!latest||update>previous||
            (update===previous&&
             String(row.evaluated_at||row.observed_at||'')>
             String(latest.evaluated_at||latest.observed_at||'')))
            latest=row;
    }
    return latest;
}
// Group verified TinyBrains observations of the same frozen suite on one
// chart, not one chart per implementation revision. Runtime identity stays
// on every point; traces and statistical overlays never span runtime changes.
function hubSharedEvaluationChart(row) {
    return String(row.suite_id||'').startsWith('tinybrains_')&&
        /^[a-f0-9]{64}$/.test(String(row.runtime_sha256||''));
}
function hubEvaluationMetricPrefix(row) {
    if(row.suite_id==='bees_design_v1')return 'eval_bees_design_combined';
    return 'eval_'+String(row.suite_id||'').replace(/-/g,'_').slice(0,12)+
        '_'+String(row.suite_sha256||'').slice(0,12)+
        '_'+(hubSharedEvaluationChart(row)?'combined':
            String(row.runtime_sha256||'unverified').slice(0,8));
}
// Metric keys intentionally carry compact fingerprints for safe matching, not
// for display. Resolve the full frozen suite from the original receipt.
function hubEvaluationSuiteName(run,suiteId) {
    const named=/^tinybrains_(nano|micro)_tiny_v([0-9]+)$/.exec(suiteId||'');
    const season=/^tinybrains_(nano|micro)_season_v([0-9]+)$/.exec(suiteId||'');
    const mini=/^tinybrains_mini_batch128_(season_)?v([0-9]+)$/.exec(suiteId||'');
    const history=/^tinybrains_mini_([a-f0-9]{20})$/.exec(suiteId||'');
    const mixed=/^tinybrains_mix_([a-f0-9]{20})_v([0-9]+)$/.exec(suiteId||'');
    const saved=run.evaluation_suite_names?.get(suiteId);
    return saved?saved.name+(mixed?' (v'+mixed[2]+')':''):
        mixed?'Mixed evaluation (v'+mixed[2]+')':
        named
        ?'TinyBrains vs '+(named[1]==='nano'?'Nano':'Micro')+' (v'+named[2]+')'
        :season?'TinyBrains vs '+(season[1]==='nano'?'Nano':'Micro')+
            ' · all season maps (v'+season[2]+')'
        :mini?'TinyBrains vs Frozen Batch 128'+
            (mini[1]?' · all season maps':'')+' (v'+mini[2]+')'
        :history?'TinyBrains vs Historical model'+
            ' · all season maps'
        :String(suiteId||'Unknown suite').replaceAll('_',' ');
}
// Number identically named suite variants within this comparison, not by
// truncated fingerprints. Exact IDs remain the matching keys.
function hubEvaluationSuiteDisplayName(runs,run,receipt) {
    if(receipt.suite_id==='bees_design_v1')return 'Bees combined evaluation';
    const name=hubEvaluationSuiteName(run,receipt.suite_id);
    const key=row=>JSON.stringify([row.suite_id,row.suite_sha256||null]);
    const variants=[...new Set(runs.flatMap(other=>
        (other.evaluation_points||[]).filter(row=>
            hubEvaluationSuiteName(other,row.suite_id)===name).map(key)))].sort();
    const index=variants.indexOf(key(receipt));
    return variants.length>1&&index>=0?name+' · suite variant '+(index+1):name;
}
function hubEvaluationRuntimeLabel(shas,sha) {
    if(!/^[a-f0-9]{64}$/.test(sha||''))return 'Unverified evaluator';
    const index=shas.indexOf(sha);
    return index<0?'Verified evaluator':'Evaluator '+(index+1);
}
// Check full identities, not display labels or model checkpoint digests.
// Applies to recorded samples only, not missing runs or intermediate updates.
function hubEvaluationComparisonStatus(samples) {
    if(!samples.length)return 'No evaluation samples';
    const known=key=>samples.filter(sample=>
        /^[a-f0-9]{64}$/.test(sample[key]||''));
    const suites=new Set(samples.map(sample=>sample.suite_id));
    const definitions=known('suite_sha256');
    const runtimes=known('runtime_sha256');
    const differences=[];
    if(suites.size>1||new Set(definitions.map(s=>s.suite_sha256)).size>1)
        differences.push('different evaluation suites or frozen definitions');
    if(new Set(runtimes.map(s=>s.runtime_sha256)).size>1)
        differences.push('different evaluator runtimes');
    if(differences.length)return 'Not comparable — '+differences.join('; ');
    if(definitions.length!==samples.length||runtimes.length!==samples.length||
        samples.some(sample=>!sample.suite_id))
        return 'Unverified — evaluation identity is incomplete';
    if(samples.length===1)return 'Verified identities — no second sample to compare';
    const trialCounts=new Set(samples.map(sample=>sample.trials));
    return 'Matching evaluation conditions'+(trialCounts.size>1
        ?' — different trial counts; compare rates, not raw counts':'');
}
function hubEvaluationMetricPresentation(runs,metricKey) {
    for(const run of runs)for(const receipt of run.evaluation_points||[]) {
        const prefix=hubEvaluationMetricPrefix(receipt);
        if(metricKey!==prefix&&!metricKey.startsWith(prefix+'_'))continue;
        const measure=metricKey===prefix?'success_rate':metricKey.slice(prefix.length+1);
        const names={
            success_rate:/^(tinybrains_|bees_)/.test(receipt.suite_id||'')?'Win rate':'Success rate',
            win_count:'Wins',loss_count:'Losses',draw_count:'Draws',
            timeout_count:'Timeouts',timeout_rate:'Timeout rate',match_count:'Matches',
            ...Object.fromEntries(['bee','human'].flatMap(f=>['win_rate','win_count','loss_count','draw_count','timeout_count','match_count','timeout_rate'].map(m=>[f+'_'+m,(f==='bee'?'Bee':'Human')+' '+m.replaceAll('_',' ')]))),
            score_rate:'Draw-adjusted score rate',
            mean_placement:'Mean finishing placement',
            top_half_rate:'Top-half finish rate',
            survival_rate:'Survival rate',gpu_strength_backend:'GPU strength backend used',
        };
        const classMetric=/^(score_rate|mean_placement|top_half_rate|trials)_(2|4|6)p$/.exec(measure);
        const classNames={
            score_rate:'draw-adjusted score rate',
            mean_placement:'mean placement',
            top_half_rate:'top-half finish rate',
            trials:'trial count',
        };
        const metricName=classMetric
            ?classMetric[2]+'-player '+classNames[classMetric[1]]
            :names[measure]||measure.replaceAll('_',' ');
        const suiteName=hubEvaluationSuiteDisplayName(runs,run,receipt);
        let definition=null;
        try {
            if(typeof receipt.suite_definition_canonical==='string')
                definition=JSON.parse(receipt.suite_definition_canonical);
        }catch { /* The immutable suite ID and hashes remain authoritative. */ }
        const runtimeShas=[...new Set(runs.flatMap(item=>item.evaluation_points||[])
            .filter(row=>hubEvaluationMetricPrefix(row)===prefix)
            .map(row=>row.runtime_sha256||null))].sort();
        const runtimeGroups=[...new Set(runs.flatMap(item=>item.evaluation_points||[])
            .filter(row=>row.suite_id===receipt.suite_id&&row.suite_sha256===receipt.suite_sha256)
            .map(row=>row.runtime_sha256||null))].sort();
        const suiteShas=[...new Set(runs.flatMap(item=>item.evaluation_points||[])
            .filter(row=>hubEvaluationMetricPrefix(row)===prefix).map(row=>row.suite_sha256))];
        const runtimeName=suiteShas.length>1?'Multiple benchmark definitions':runtimeShas.length>1?'Multiple evaluators':
            hubEvaluationRuntimeLabel(runtimeGroups,receipt.runtime_sha256);
        return {title:suiteName+' — '+metricName,suiteName,metricName,measure,
            suiteId:receipt.suite_id,suiteSha:receipt.suite_sha256,
            runtimeSha:receipt.runtime_sha256||null,runtimeShas,suiteShas,runtimeName,definition};
    }
    return null;
}
function hubEvaluationMetricSummary(runs,metricKey,identity) {
    const recorded=runs.map(run=>({
        run,points:hubComparisonPoints(run).filter(point=>
            point.evaluation_identity&&
            Number.isFinite(point.metrics?.[metricKey]?.value)),
    }));
    const samples=recorded.flatMap(({run,points})=>
        points.map(point=>({run,point})));
    const represented=recorded.filter(entry=>entry.points.length).length;
    const descriptor=identity.suiteName+' · '+(identity.suiteShas?.length>1
        ?'Different benchmark definitions. Points share a metric name, not identical conditions; compare matching suite/runtime groups only.'
        :identity.runtimeShas.length>1
        ?'Different evaluator runtimes. Compare matching evaluator groups only; marker shapes distinguish groups, guides stop when the runtime changes, and pooled means are disabled.'
        :/^[a-f0-9]{64}$/.test(identity.runtimeSha||'')
            ?'Matching frozen suite and evaluator identities for recorded points.'
            :'Evaluator identity unverified; comparability is not established.');
    const definition=identity.definition;
    const conditions=definition&&Array.isArray(definition.maps)&&
        Array.isArray(definition.seeds)
        ?' '+definition.maps.join(', ')+' · '+definition.seeds.length+
            ' fixed seeds'+(Number.isSafeInteger(definition.max_turns)
                ?' · max '+definition.max_turns+' turns':'')+'.'
        :'';
    const coverage=samples.length+' recorded evaluation '+
        (samples.length===1?'point':'points')+' across '+represented+
        ' of '+runs.length+' selected '+(runs.length===1?'run':'runs')+'.';
    if(samples.length===1) {
        const {run,point}=samples[0],metric=point.metrics[metricKey];
        const observed=metric.unit==='ratio'
            ?(metric.value*100).toFixed(2)+'%'
            :Number(metric.value).toLocaleString(undefined,{maximumFractionDigits:2});
        return descriptor+conditions+' '+coverage+' Run '+run.slot+
            ', update '+point.steps_completed+': '+observed+
            (Number.isSafeInteger(point.evaluation_identity.trials)
                ?' from '+point.evaluation_identity.trials+' games':'')+
            '. One point cannot show a learning trend; further checkpoint evaluations are needed.';
    }
    return descriptor+conditions+' '+coverage+
        (samples.length===0?' No recorded results for this metric yet.':
            ' Dashed guides connect recorded checkpoints only; intermediate model performance was not evaluated.');
}
// A render uses immutable run snapshots. Reuse the same evaluated points
// across the metric catalog, charts, summaries and exports.
const hubComparisonPointCache=new WeakMap();
function hubComparisonPoints(run) {
    if(hubComparisonPointCache.has(run))return hubComparisonPointCache.get(run);
    const training=run.points.length?run.points:
        [run.job.live_execution?.progress||run.job.final_progress].filter(Boolean);
    // Native chart payloads retain one verified definition per immutable
    // suite/runtime instead of repeating it on every checkpoint. Keep the
    // inspector available for all points in the same identity cohort.
    const definitions=new Map();
    for(const receipt of run.evaluation_points||[])
        if(typeof receipt.suite_definition_canonical==='string')
            definitions.set(JSON.stringify([
                receipt.suite_id,receipt.suite_sha256,
                receipt.runtime_sha256||null,
            ]),receipt.suite_definition_canonical);
    const evaluated=(run.evaluation_points||[]).filter(row=>
        Number.isSafeInteger(row.steps_completed)&&row.steps_completed>=0&&
        typeof row.suite_id==='string'&&
        /^[a-f0-9]{64}$/.test(row.suite_sha256||'')&&
        Number.isSafeInteger(row.successes)&&Number.isSafeInteger(row.trials)&&
        row.trials>0&&row.successes>=0&&row.successes<=row.trials)
        .map(row=>{
            const prefix=hubEvaluationMetricPrefix(row);
            const outcomeMetrics={...row.metrics};
            if(row.suite_id?.startsWith('bees_')&&outcomeMetrics.timeout_count?.unit==='count') {
                const timeout=outcomeMetrics.timeout_count.value;
                const losses=outcomeMetrics.loss_count?.value,draws=outcomeMetrics.draw_count?.value;
                if([timeout,losses,draws].every(n=>Number.isSafeInteger(n)&&n>=0)&&
                    timeout+losses+draws+row.successes===row.trials) {
                    outcomeMetrics.win_count={value:row.successes,unit:'count'};
                    outcomeMetrics.match_count={value:row.trials,unit:'count'};
                    outcomeMetrics.timeout_rate={value:timeout/row.trials,unit:'ratio'};
                }
            }
            const details=Object.entries(outcomeMetrics)
                .filter(([name,item])=>/^[a-z][a-z0-9_]{0,47}$/.test(name)&&
                    item&&Number.isFinite(item.value)&&
                    ['count','ratio','scalar','seconds'].includes(item.unit))
                .map(([name,item])=>[prefix+'_'+name,item]);
            return {
                steps_completed:row.steps_completed,
                segment_id:'independent-evaluation',
                source_modified_at:row.evaluated_at||row.observed_at,
                observed_at:row.observed_at,break_before:false,
                evaluation_identity:{
                    suite_id:row.suite_id,suite_sha256:row.suite_sha256,
                    suite_definition_canonical:
                        row.suite_definition_canonical||
                        definitions.get(JSON.stringify([
                            row.suite_id,row.suite_sha256,
                            row.runtime_sha256||null,
                        ]))||null,
                    checkpoint_sha256:row.checkpoint_sha256,
                    dispatch_id:row.dispatch_id,
                    runtime_sha256:row.runtime_sha256||null,
                    evaluated_at:row.evaluated_at||row.observed_at,
                    source_kind:row.source_kind||null,
                    source_report_sha256:row.source_report_sha256||null,
                    source_checkpoint_name:row.source_checkpoint_name||null,
                    trials:row.trials,successes:row.successes,
                    comparison_status:row.comparison_status||'complete',
                    superseded_by_checkpoint_sha256:
                        row.superseded_by_checkpoint_sha256||null,
                    superseded_by_steps_completed:
                        row.superseded_by_steps_completed??null,
                },
                metrics:{[prefix]:{value:row.successes/row.trials,unit:'ratio'},
                    ...Object.fromEntries(details)},
            };
        });
    // Independent evaluations never synthesize trainer timing metrics.
    const points=evaluated.length?[...training,...evaluated].sort((a,b)=>
        (a.steps_completed??0)-(b.steps_completed??0)):training;
    hubComparisonPointCache.set(run,points);
    return points;
}
// Use observed scheduled stages, not replayed arena stages or inferred
// wall-clock boundaries. Sparse histories mark the first retained sample
// reporting a changed stage; no transition is inferred before the first.
function hubComparisonCurriculumChanges(points,xKey,includeSteps=false) {
    const changes=[];
    let previous=null;
    for(const point of points) {
        if(point.evaluation_identity)continue;
        const stage=point.metrics?.curriculum_stage?.value;
        if(!Number.isSafeInteger(stage)||stage<1)continue;
        const coordinate=hubComparisonAxisValue(point,xKey);
        if(coordinate===null)continue;
        if(previous!==null&&stage!==previous)
            changes.push({stage,coordinate,...(includeSteps?{steps:point.steps_completed}:{})});
        previous=stage;
    }
    return changes;
}
function hubCurriculumMarkerDescription(job,change) {
    const {stage,steps}=change;
    const plan=job.frozen_parameters?.curriculum;
    const stages=Array.isArray(plan?.stages)?plan.stages:[];
    const definition=stages[stage-1];
    const lines=[hubJobLabel(job),'Stage '+stage+(definition?.name?' · '+definition.name:'')];
    if(Number.isSafeInteger(steps))lines.push('First recorded sample: '+steps.toLocaleString()+' steps');
    if(!definition) {
        lines.push('Stage definition unavailable');
        return lines.join('\n');
    }
    const preceding=stages.slice(0,stage-1);
    if(preceding.every(s=>Number.isSafeInteger(s.steps))) {
        const boundary=preceding.reduce((sum,s)=>sum+s.steps,0);
        lines.push('Scheduled start: '+boundary.toLocaleString()+' steps');
    }
    if(Number.isSafeInteger(definition.steps))
        lines.push('Stage length: '+definition.steps.toLocaleString()+' steps');
    const overrides=Array.isArray(definition.environment_args)?definition.environment_args:[];
    lines.push('Parameter overrides: '+(overrides.length?'':'none'));
    for(const argument of overrides)lines.push(String(argument));
    if(Object.hasOwn(definition,'self_play_latest_ratio'))
        lines.push('Latest opponent probability: '+(100*definition.self_play_latest_ratio).toLocaleString()+'%');
    if(Array.isArray(definition.replay_stages)) {
        lines.push('Replay stages: '+(definition.replay_stages.join(', ')||'none'));
        if(definition.replay_stages.length)
            lines.push('Replay fraction: '+(100*(plan.replay_fraction??0.2)).toLocaleString()+'%');
    }
    return lines.join('\n');
}
function hubBeesCurriculumSummary(job,step) {
    const stages=job?.frozen_parameters?.curriculum?.stages;
    if(job?.project_id!=='bees_native'||!Array.isArray(stages)||!stages.length)return '';
    let remaining=Math.max(0,Number.isSafeInteger(step)?step:0);
    for(const [i,stage] of stages.entries()) {
        if(remaining<stage.steps||i===stages.length-1) {
            const done=Math.min(remaining,stage.steps);
            const metrics=(job.live_execution?.progress||job.final_progress)?.metrics||{};
            const reportedStage=metrics.curriculum_stage?.value;
            const fraction=metrics.curriculum_actual_replay_fraction?.value;
            const target=stage.replay_stages?.length?(job.frozen_parameters.curriculum.replay_fraction??0.2):0;
            const replay=reportedStage===i+1&&Number.isFinite(fraction)
                ?' · Earlier experience '+(fraction*100).toFixed(1)+'% / target '+(target*100).toFixed(1)+'%'
                :target?' · Earlier experience target '+(target*100).toFixed(1)+'%':'';
            const next=stages[i+1];
            return 'Scheduled stage '+(i+1)+'/'+stages.length+' · '+stage.name+
                ' · '+done.toLocaleString()+'/'+stage.steps.toLocaleString()+' learning steps'+replay+
                (next?' · Next: '+next.name+
                    ((next.environment_args||[]).length?' ('+next.environment_args.join(', ')+')':''):'');
        }
        remaining-=stage.steps;
    }
    return '';
}
// Released legacy claims may retain the original WAN placement even when the
// job no longer has an assigned machine. Never guess an ambiguous placement.
function hubWanHistoricalMachine(job,leases) {
    if(job?.assigned_machine_id||job?.continuation_machine_id)
        return job.assigned_machine_id||job.continuation_machine_id;
    const matches=leases.filter(l=>l.job_id===job?.id&&l.project_id===job.project_id&&
        l.issued_by==='experiment-hub'&&l.machine_id);
    const exact=job.lease_id&&matches.find(l=>l.id===job.lease_id);
    if(exact)return exact.machine_id;
    const machines=[...new Set(matches.map(l=>l.machine_id))];
    return machines.length===1?machines[0]:'';
}
// Presentation only: report existing authenticated update and runtime facts.
// No new reservation or native execution prerequisites are introduced.
function hubBeesReadiness(machine,state,hubUpdate) {
    const releases=state.software_release_catalog;
    const native=machine.design_catalog?.bees_native,actor=machine.design_catalog?.bees_rollout;
    const local=Boolean(native),pin=native||actor;
    const reports=state.machine_software?.[machine.id]||{};
    const active=state.machine_active_software?.[machine.id]||{};
    const requested=(state.machine_software_requests?.[machine.id]||[]).includes('bees')||
        (machine.bootstrap_projects||[]).includes('bees');
    if(!pin&&!requested&&!machine.installed_projects?.some(p=>p==='bees_native'||p==='bees_rollout'))return null;
    const result=(level,reason)=>({level,reason});
    if(machine.status!=='connected')return result('red','Offline or connection unverified');
    if(!machine.local_executor_enabled)return result('red','Native execution unavailable');
    if(machine.native_preflight_passed!==true)
        return result('red',machine.native_preflight_reason||'Native preflight has not passed');
    if(pin?.activation_status==='failed')
        return result('red',pin.activation_issue||'Unity activation failed');
    for(const component of ['worker','bees']) {
        if(reports[component]?.status==='failed')
            return result('red',reports[component].message||component+' update failed');
        if(releases?.errors?.[component])
            return result('red',component+' release: '+releases.errors[component]);
    }
    if(machine.software_update_blocked)return result('yellow','Software update in progress');
    if(!pin||!machine.installed_projects?.includes(local?'bees_native':'bees_rollout'))
        return result('yellow','Bees runtime installation pending');
    if(machine.agent_platform==='linux'&&(
        machine.execution_capabilities?.cgroup_v2_detected!==true||
        !['cpu','memory'].every(key=>machine.execution_capabilities?.cgroup_controllers?.includes(key))))
        return result('red','Linux CPU/RAM isolation unavailable');
    if(pin.activation_status!=='active')return result('yellow','Unity activation '+(pin.activation_status||'unverified'));
    if(pin.selected_release_sha256&&pin.selected_release_sha256!==pin.wan_release_sha256)
        return result('yellow','Selected Unity build awaiting activation');
    const latestBees=releases?.bees_platforms?.[machine.agent_platform];
    if(!latestBees)return result('yellow','Latest Bees release not yet published');
    const publishedMatches=['wan_key_fingerprint','runtime_version','trainer_sha256','worker_payload_sha256']
        .every(k=>Boolean(latestBees[k])&&pin[k]===latestBees[k])&&
        pin.wan_release_sha256===latestBees.sha256;
    if(!publishedMatches)return result('yellow','Awaiting matching Bees release');
    if(local) {
        if(![2,3].includes(pin.native_job_protocol))
            return result('red','Native learner runner outdated');
        if(latestBees.learner_machine_id!==machine.id)
            return result('yellow','Published learner identity differs');
        if(hubUpdate?.level!=='green')
            return result(hubUpdate?.level||'yellow',hubUpdate?.reason||'Hub source status not yet verified');
    }else {
        for(const [component,latest] of [['worker',releases?.components?.worker],['bees',latestBees]]) {
            const installed=active[component]||(reports[component]?.status==='active'?reports[component]:null);
            if(!latest||!installed||installed.version!==latest.version||installed.sha256!==latest.sha256||
                latest.activation_ready===false)
                return result('yellow',component+' update pending or active version unverified');
        }
        const owner=state.machines.find(m=>m.id===(pin.wan_target_machine_id||latestBees.learner_machine_id));
        const learner=owner?.design_catalog?.bees_native;
        if(!learner||owner.status!=='connected'||learner.activation_status!=='active'||
            !['wan_release_sha256','runtime_version','trainer_sha256','wan_key_fingerprint']
                .every(k=>Boolean(pin[k])&&pin[k]===learner[k])||
            pin.wan_direct_host&&(pin.wan_direct_host!==learner.wan_tailnet_host||pin.wan_direct_port!==learner.wan_broker_port))
            return result('yellow','Awaiting compatible connected learner');
    }
    return result('green',local?'Active learner build published; Hub source current':'Current worker and Bees releases; compatible learner');
}
function hubReadinessMark(level,label) {
    const node=document.createElement('strong');
    node.textContent='● '+label;
    node.style.color={red:'#b42318',yellow:'#996500',green:'#157347'}[level];
    return node;
}
function hubJobLabel(job,machineName=job?.assigned_machine_id) {
    const configuration=job?.configuration_name||job?.configuration_id||'Unnamed run';
    const base=job?.run_name?job.run_name+' · '+configuration:configuration;
    return base+(job?.project_id==='bees_rollout'&&machineName?' · '+machineName:'')+(job?.frozen_parameters?.training_stage
        ?' · '+job.frozen_parameters.training_stage.replaceAll('_',' '):'');
}
// Chart keys abbreviate full frozen suite and runtime fingerprints.
// Abbreviation collisions, or an unknown runtime in a multi-run view,
// must not create a synthetic comparison between unrelated evaluators.
// Preserve full original receipts in the archive and complete exports.
function hubEvaluationPrefixConflicts(runs) {
    const seen=new Map(),conflicts=new Set();
    for(const run of runs)for(const row of run.evaluation_points||[]) {
        const prefix=hubEvaluationMetricPrefix(row);
        const identity=JSON.stringify(row.suite_id==='bees_design_v1'
            ?[row.suite_id]:[row.suite_id,row.suite_sha256,
                hubSharedEvaluationChart(row)?'combined':row.runtime_sha256||null]);
        if(seen.has(prefix)&&seen.get(prefix)!==identity||
            runs.length>1&&!/^[a-f0-9]{64}$/.test(
                String(row.runtime_sha256||'')))
            conflicts.add(prefix);
        else seen.set(prefix,identity);
    }
    return conflicts;
}
function hubGenericMetricCatalog(runs) {
    const types=new Map(),conflicts=hubEvaluationPrefixConflicts(runs);
    for(const run of runs)for(const point of hubComparisonPoints(run))
        for(const [key,metric] of Object.entries(point.metrics||{})) {
            if([...conflicts].some(prefix=>
                key===prefix||key.startsWith(prefix+'_')))continue;
            if(!types.has(key))types.set(key,new Set());
            types.get(key).add(metric.unit);
        }
    return [...types].sort(([a],[b])=>a.localeCompare(b))
        .map(([key,units])=>({key,units:[...units]}));
}

const HUB_METRIC_DESCRIPTIONS=Object.freeze({
    host_cpu_energy_wh: "Cumulative measured CPU-package energy on this job's machine, in Wh. Available only for readable package counters and unshared host claims; not whole-system or process energy.",
    host_gpu_energy_wh: "Cumulative energy from sampled exclusively bound physical GPU power on this job's machine, in Wh. Includes other activity on those devices; missing samples are not estimated.",
    host_measured_energy_wh: "Sum of available measured CPU-package and bound discrete GPU energy on this job's machine, in Wh. Excludes unmeasured components and wall-outlet losses.",
    host_energy_coverage_pct: "Percentage of eligible component-seconds with valid energy measurements on this job's machine. Missing sensors and shared hardware lower coverage; disconnected gaps are reported separately.",
    run_measured_energy_wh: "Cumulative measured CPU-package and bound GPU energy for this job and its Bees WAN actors, in watt-hours. A partial hardware measurement, not total electricity at the wall.",
    run_measured_energy_kwh: "Cumulative measured CPU-package and bound GPU energy across the run's machines, in kilowatt-hours (1 kWh = 1,000 Wh). Missing measurements are not estimated.",
    run_cpu_energy_wh: "Cumulative measured CPU-package energy across the run's machines, in Wh. Unavailable CPU sensors and shared hosts are excluded.",
    run_gpu_energy_wh: "Cumulative measured energy of exclusively bound physical GPUs across the run's machines, in Wh, estimated by integrating successive board-power samples.",
    run_average_measured_power_w: "Measured component energy divided by the elapsed wall-clock span of retained run observations, in watts. Includes gaps in that span and excludes unmeasured energy.",
    run_peak_measured_power_w: "Highest approximate sum of recent measured component power observed at a run heartbeat. Remote samples are asynchronous; this is not an instantaneous electrical peak.",
    run_steps_per_wh: "Learner environment steps advanced since the first retained step observation divided by measured run Wh. Partial sensor coverage can inflate this ratio; compare matching coverage and scope.",
    run_kwh_per_billion_steps: "Measured run energy in kWh per billion learner environment steps advanced since the first retained step observation. Compare only matching sensor coverage and workload.",
    run_energy_coverage_pct: "Percentage of eligible CPU-package and bound-GPU component-seconds with valid energy measurements across the run. Does not cover periods before telemetry began or disconnected gaps.",
    run_energy_unobserved_machine_seconds: "Sum of elapsed seconds between same-dispatch machine observations that could not be safely integrated. May include downtime; no energy is extrapolated through these gaps.",
    run_current_stage_energy_wh: "Measured run energy assigned to the currently reported curriculum stage. Intervals with different or unavailable endpoint stage labels remain unassigned; remote stage labels are asynchronous.",
    run_unassigned_stage_energy_wh: "Measured run energy not assigned to a curriculum stage because the endpoint stage labels differed or were unavailable.",
    lineage_measured_energy_wh: "Sum of retained measured energy for this run and its explicit continuation ancestors, including their WAN actors. May include work discarded by resuming from an earlier checkpoint; absent history is not estimated.",
    training_steps: "Total ML-Agents training steps, including any steps restored from a checkpoint. Use to locate progress along a continued training run.",
    training_steps_this_job: "Training steps collected since this job started, excluding the starting checkpoint. Use to compare how much new experience jobs collect.",
    learner_progress_age_seconds: "Seconds since the last learner progress sample. A growing age can indicate a stalled learner or a long PPO update.",
    mean_group_reward: "Average cumulative reward earned by a training group over an episode. Reflects the configured reward function, not necessarily win rate.",
    extrinsic_value_estimate: "Average critic prediction of future environment reward. Shows what returns the critic expects; compare with actual reward and value loss.",
    extrinsic_baseline_estimate: "Average MA-POCA baseline prediction used to estimate agents' contributions to group reward. Helps diagnose the critic, not combat strength.",
    ppo_updates_this_job: "Number of PPO updates completed since this job started. Use to compare learning progress independently of collected training steps.",
    ppo_total_seconds: "Total seconds spent in completed PPO updates during this job. Compare with elapsed training time to locate optimization bottlenecks.",
    ppo_total_minibatches: "Total PPO minibatches processed during this job. Measures optimizer workload rather than the number of new experiences collected.",
    ppo_update_seconds: "Seconds spent on the latest completed PPO update. Compare across batch sizes to assess optimization speed.",
    ppo_materialize_seconds: "Seconds spent preparing experiences for the latest PPO update. High values can reveal a slow data preparation pipeline.",
    ppo_update_experiences: "Number of experiences used in the latest PPO update. Explains differences in optimizer workload between updates.",
    ppo_minibatches_per_second: "Minibatches processed in the latest PPO update divided by its duration in seconds. Compare with the same minibatch size to assess optimizer throughput.",
    ppo_busy_fraction: "Total completed PPO update time divided by elapsed training time, capped at 1. A high fraction suggests optimization dominates training time.",
    environment_steps_per_second: "Completed learner steps divided by elapsed seconds. Compare reconstructs rates from consecutive retained counter and source-clock samples, including intervals with no progress during optimization. Rolling and overall means use total steps divided by total elapsed seconds.",
    mean_episode_steps: "Average number of environment steps per completed training episode. Helps distinguish short fights from prolonged engagements.",
    policy_entropy: "Average uncertainty of the policy's action distribution. Falling entropy suggests less exploration; compare with outcomes to detect premature convergence.",
    self_play_elo: "ML-Agents self-play rating relative to the training opponent pool. Useful for tracking relative performance within that pool, not comparing absolute strength across changing pools.",
    self_play_win_rate: "ML-Agents-reported self-play win fraction against its training opponents. Opponent difficulty can change, so use fixed evaluations to measure improvement.",
    evaluation_elapsed_seconds: "Seconds since the final checkpoint benchmark began. Use to assess evaluation overhead separately from training time.",
    evaluation_cases_total: "Number of scenario cases planned for the final checkpoint benchmark. Denominator for tracking benchmark completion.",
    evaluation_cases_completed: "Number of final benchmark scenarios whose results have been verified. Compare with planned cases to track progress.",
    evaluation_matches_completed: "Number of matches in verified final benchmark cases so far. Shows completed evaluation work, not training experience.",
    evaluation_matches: "Total matches in the completed final checkpoint benchmark. Indicates sample size behind its win and score rates.",
    evaluation_cases: "Number of scenario cases in the completed final checkpoint benchmark. Indicates breadth of the benchmark.",
    evaluation_win_rate: "Final checkpoint benchmark wins divided by all evaluated matches, including draws and timeouts. Measures performance against the configured evaluation opponents.",
    evaluation_timeout_rate: "Final checkpoint benchmark timeouts divided by all evaluated matches. High values suggest the policy often fails to resolve a fight within the limit.",
    evaluation_score_rate: "Final benchmark wins plus half of non-timeout draws, divided by all matches. Losses and timeouts score zero. Compare only identical benchmark conditions.",
    policy_candidate_ready: "1 when the final policy candidate has been published and verified. Indicates artifact readiness, not that the policy improved.",
    wan_active_actors: "Number of active remote rollout actors reported by the broker. Helps check that distributed collectors are participating.",
    wan_active_environments: "Number of active remote Unity environments reported by the broker. Helps assess whether remote simulation capacity is in use.",
    wan_remote_steps_per_second: "Remote rollout step rate reported by the WAN broker. Use to assess remote experience collection throughput.",
    wan_trainer_steps_per_second: "Trainer step rate reported by the WAN broker. Compare with remote collection rate to identify learner-side bottlenecks.",
    wan_trajectory_queue_batches: "Number of trajectory batches queued at the WAN broker. A growing queue suggests collection is outpacing consumption.",
    wan_backpressure_last_minute: "Number of broker backpressure events in the past minute. Frequent events indicate remote collection is being constrained by the data pipeline.",
    draw_rate: "Non-timeout draws divided by all completed training episodes in the observation interval. Useful for detecting unresolved or evenly matched fights.",
    timeout_rate: "Timed-out episodes divided by all completed training episodes in the observation interval. High values can indicate ineffective combat or a restrictive time limit.",
    training_score_rate: "Wins plus half-weighted draws divided by completed matches. Tracks training outcomes, but opponent rotation can change difficulty.",
    training_win_rate: "Wins divided by wins, losses and draws. Use with match count and opponent difficulty; unlike score rate, draws earn no credit.",
    training_completed_matches: "Wins + losses + draws reported by the trainer. The denominator for win/score rates; small samples make rates unstable.",
    training_matches_2p: "Completed 2-player learner matches in this PPO update, across all collectors. These are observed games, not configured boards.",
    training_matches_4p: "Completed 4-player learner matches in this PPO update, across all collectors.",
    training_matches_6p: "Completed 6-player learner matches in this PPO update, across all collectors.",
    training_share_2p: "2-player share of completed matches in this update. Compare sustained values with the map inventory and throughput.",
    training_share_4p: "4-player share of completed matches in this update.",
    training_share_6p: "6-player share of completed matches in this update.",
    training_distinct_maps: "Number of different maps represented by completed learner matches in this PPO update.",
    training_map_coverage_ratio: "Distinct completed-match maps divided by configured maps in this PPO update; use multiple updates for cumulative exposure.",
    training_mean_score_margin: "Learner score minus the mean opponent score, averaged over matches with valid scores for both sides. Above zero indicates a scoring edge.",
    training_wins: "Won matches in the reported training update. Compare as a fraction of all completed matches, not as a standalone success count.",
    training_losses: "Lost matches in the reported update. A rise may reflect harder opponents or more matches, not necessarily worse play.",
    training_draws: "Tied matches in the reported update. They contribute half a point to score rate but none to win rate.",
    training_mean_score: "Learner points averaged over matches with valid recorded scores. Raw points are comparable only under the same scoring rules.",
    food_gathered_exact: "Total food collected in matches with authoritative game accounting. Compare with verified-match count; do not treat as food per match.",
    combat_kills_exact: "Total confirmed opponent kills in matches with authoritative combat records. Pair with verified-match count and match outcomes.",
    ant_decisions_per_second: "Ant actions generated divided by the whole training-update duration. Measures useful action throughput, not policy strength.",
    engine_steps_per_second: "Simulator steps divided by the whole training-update duration. A step can advance multiple ants; compare alongside ant decisions/s.",
    total_ppo_updates: "Number of optimizer updates completed. Indicates training progress, not how much learning each update achieved.",
    update_wall_time: "Elapsed seconds for the completed update, including collection and optimization. Rising time lowers updates/s unless more work is processed.",
    active_training_time: "Trainer-reported active execution time; use to compare work excluding any pauses the trainer does not count.",
    elapsed_training_seconds: "Trainer's elapsed clock since training began. Distinct from active time and Hub observation timestamps.",
    training_recent_mean_completed_lifespan: "Mean age at death/extinction among recently finished lives; ongoing lives are excluded, so survivors bias this downward.",
    training_recent_deaths: "Finished courier/colony lives supplying the recent lifespan average. Indicates sample size; not all-time deaths.",
    training_mean_active_age: "Mean age of couriers still alive at the checkpoint. Complements completed lifespans, which omit survivors.",
    training_oldest_active_age: "Age of the longest-surviving active courier/colony. Helps detect outliers; not typical survival.",
    training_active_couriers: "Couriers alive when checkpoint status was recorded. Population alone can rise without successful food delivery.",
    training_mean_active_colony_age: "Mean age of colonies still alive. Complements extinction counts and excludes extinct colonies.",
    training_active_colonies: "Colonies still alive at the checkpoint. Use with birth/death and food-supply measures to assess sustainability.",
    selection_candidate_survival_score: "Candidate's score in the rotating-seed selection matchup. Compare with incumbent score from the same round, not fixed benchmarks.",
    selection_incumbent_survival_score: "Current champion's score in the same selection matchup. The candidate must beat this moving baseline to warrant promotion.",
    selection_champion_promoted: "1 if the candidate replaced the champion at this selection decision, otherwise 0. A decision outcome, not a quality score.",
    selection_evaluation_round: "Training round that produced the latest selection comparison; distinguishes an older selection result from the current checkpoint.",
    selection_candidate_mean_deliveries: "Completed nest deliveries per evaluated life/colony for the selected candidate. Unlike pickups, these actually return food.",
    selection_candidate_pickup_rate: "Share of candidate evaluation lives with at least one pickup. Use deliveries too: carrying food without returning it is incomplete.",
    selection_candidate_mean_steps_per_delivery: "Total evaluation steps divided by returned-food deliveries; lower means fewer steps per successful return. Undefined with no returns.",
    selection_candidate_survival_rate: "Share of evaluated lives alive at the test horizon. Measures bounded survival, not unlimited lifespan.",
    selection_candidate_mean_lifespan: "Average age observed during selection; lives still alive at the horizon are censored, so long survival may be understated.",
    selection_candidate_gross_energy_per_step: "Delivery energy minus survival/movement costs, per evaluated step. Positive values suggest a sustainable food-foraging loop.",
    selection_candidate_mean_feedings: "Feedings per evaluated colony. Indicates whether gathered food supports existing members, not just whether it was collected.",
    selection_candidate_mean_births: "New members per evaluated colony. Interpret together with feeding and deaths; growth alone may be unsustainable.",
    benchmark_round: "Checkpoint round of the last fixed reporting benchmark, which may lag the current model. Check this before interpreting benchmark curves.",
    benchmark_survival_rate: "Fraction surviving a fixed-horizon reporting test. More comparable over time than rotating selection matchups if test rules match.",
    benchmark_mean_lifespan: "Mean observed age in the fixed test. Survivors reaching its horizon are censored, so it can understate eventual lifespan.",
    benchmark_mean_deliveries: "Returned-food deliveries per fixed-scenario evaluation. Tracks task success without relying on changing selection opponents.",
    benchmark_pickup_rate: "Share of fixed-test lives that collect any food. High pickup with low delivery reveals a return-to-nest problem.",
    benchmark_mean_steps_per_delivery: "Test steps divided by completed food deliveries. Falling values imply more efficient returns under unchanged test rules.",
    benchmark_gross_energy_per_step: "Net delivery energy after task costs, averaged per benchmark step. Tracks whether the policy can sustain itself.",
    benchmark_mean_feedings: "Mean feedings per test colony. Pair with food deliveries and population to see whether food reaches dependents.",
    benchmark_mean_births: "Mean offspring per test colony. Combine with survival and food supply rather than treating births alone as success.",
    job_cpu_cores: "CPU-time increase divided by sample elapsed time, expressed as fully busy core equivalents. Useful for checking whether allocated CPUs are used.",
    job_cpu_lease_utilization_pct: "Observed core equivalents ÷ CPUs leased to this job × 100. Low utilization suggests unused quota, blocking or non-CPU bottlenecks.",
    job_memory_mb: "Current memory charged to the supervised job's native process group. Excludes unrelated host use; compare against its RAM lease.",
    job_memory_lease_utilization_pct: "Supervised-job memory divided by its RAM limit × 100. Near 100% means little headroom for batches or worker spikes.",
    job_cpu_throttled_seconds: "Cumulative time the job's CPU cgroup was held back by its quota. Rising quickly can cap simulation throughput.",
    job_cpu_throttle_events: "Cumulative CPU quota-throttling periods/events. Rising with low throughput suggests CPU entitlement limits.",
    host_cpu_busy_pct: "Share of whole-machine CPU capacity busy, including other work. Helps distinguish job underuse from a generally saturated host.",
    host_gpu_busy_pct: "Physical GPU's reported busy percentage, not exclusive utilization by this job. Compare with PPO time to find learner bottlenecks.",
    pipeline_gpu_host_busy_device_share: "Fraction of assigned physical GPUs with at least 90% host occupancy. Zero means no device reached that threshold, not that the GPUs were idle.",
    pipeline_gpu_host_mean_busy_fraction: "Mean measured host occupancy across all assigned physical GPUs, expressed as a fraction of 1. Includes other processes; omitted when any assigned device measurement is missing.",
    host_gpu_vram_mb: "Memory occupied on the physical GPU by all processes. Check available headroom; it is not this job's VRAM allocation.",
    host_gpu_temperature_c: "Reported GPU device temperature. Watch trends with workload and power; thresholds depend on the exact GPU.",
    host_gpu_hotspot_temperature_c: "Hottest reported on-die/junction point, often above the general GPU temperature. Sudden rises can warrant cooling inspection.",
    host_gpu_power_w: "Current board power measured by the GPU, including other processes. Use with busy rate to understand device load, not per-job energy.",
    collection_seconds: "Time spent gathering experience for the reported update. A large share relative to optimization indicates collection-bound training.",
    optimization_seconds: "Time updating network weights from collected experience. If this dominates update time, PPO is learner-bound.",
    ppo_metric_readback_seconds: "Time transferring PPO diagnostics back from the device to host code. Large values can expose synchronization overhead.",
    loss: "Trainer's aggregate optimization objective for the update. Its scale mixes components; decreasing loss does not demonstrate better game play.",
    policy_loss: "Policy component of the PPO objective. Indicates optimizer behavior, not win rate or food-delivery success.",
    value_loss: "Error in the estimated future return/value function. High values may mean poor value predictions or noisy rewards.",
    entropy: "Uncertainty of the learned action distribution. Falling entropy usually means less exploration; inspect with outcomes to detect premature convergence.",
    mean_reward: "Reward averaged over training experience under the configured reward shaping. Compare only with the same task and rewards.",

    training_scored_matches: "Matches with a valid learner score; denominator for mean score. May differ from completed matches when scores are missing.",
    training_opponent_margin_matches: "Scored matches with at least one opponent to compare against. The denominator for mean score margin.",
    training_mean_match_turns: "Mean duration in turns for matches reporting a turn count. Long games may signal survival or stalemate, not necessarily better play.",
    food_gathered_verified_matches: "Matches providing authoritative food totals. Use to normalize food_gathered_exact, which is a sum across these matches.",
    food_disappearances_near_own_ant: "Food vanishing near a friendly ant in observed states. Proxy for possible collection, not proof that this ant picked it up.",
    visible_food_mean: "Food visible in sampled board observations (food count ÷ observation samples). Helps separate scarce maps from weak foraging.",
    combat_kills_verified_matches: "Matches providing authoritative kill totals. Use to normalize combat_kills_exact before comparing runs.",
    births_observed: "Birth events seen in gameplay observations. Rising births can indicate growth but should be paired with deaths and food availability.",
    deaths_observed: "Ant deaths seen in gameplay observations. Compare with births and population; total rises with longer or larger matches.",
    population_mean: "Average population reported during gameplay sampling. An occupancy measure that can hide colony collapse in individual matches.",
    population_peak: "Maximum simultaneous population observed in the reporting update. Reveals peaks that mean population smooths away.",
    combat_exposure_fraction: "Combat-exposed ant-turns divided by all observed ant-turns. Separates combat-heavy experience from peaceful foraging.",
    colony_window_rounds: "Number of recently completed training rounds sampled (1–20). Check this before comparing raw event counts across checkpoints.",
    colony_window_pickups: "Food items taken from the map in the sampled training rounds. Pickup without later delivery may not help the nest.",
    colony_window_deliveries: "Food items returned to the nest in the sampled rounds. Direct measure of completed foraging, unlike pickups.",
    colony_window_feedings: "Times stored food was used to feed colony members. Low feeding despite deliveries may expose poor food use.",
    colony_window_births: "New colony members produced in the sampled rounds. Sustainable growth also requires enough feeding and survival.",
    colony_window_courier_deaths: "Courier losses from any cause in the sampled rounds. Compare with births and population to assess colony viability.",
    colony_window_energy_deaths: "Courier deaths caused by depleted energy. High counts can indicate an unsustainable travel/feeding balance.",
    colony_window_combat_deaths: "Courier deaths caused by fighting. Separates combat losses from starvation or energy exhaustion.",
    colony_window_combat_encounters: "Interactions that entered combat in the sampled rounds. Higher exposure can explain deaths unrelated to foraging skill.",
    colony_window_combat_rounds_won: "Individual combat rounds won in the sampled window. Pair with rounds lost and deaths, not just encounter counts.",
    colony_window_combat_rounds_lost: "Individual combat rounds lost in the sampled window. Useful with wins to distinguish exposure from combat success.",
    colony_window_colony_extinctions: "Times the trained colony lost all members in sampled rounds. A strong failure signal; compare under equal mode and horizon.",
    colony_window_opponent_extinctions: "Opposing colonies eliminated in sampled rounds. Measures competitive elimination, not delivery efficiency.",
    colony_window_contested_pickup_attempts: "Food pickup attempts made while resources were contested. Shows how often foraging runs into competitors.",
    colony_window_opponent_contests_won: "Food contests won against opponents. Interpret against contested attempts to assess competitive pickup success.",
    colony_window_feeding_opportunities: "Moments when couriers could choose to stay for feeding. Denominator for feeding-stay behavior.",
    colony_window_feeding_stay_choices: "Feeding opportunities when a courier chose to stay. Compare with opportunities to see if it uses feeding options.",
    colony_window_messages_written: "Messages sent by couriers with learned communication enabled. Measures usage, not whether messages improve teamwork.",
    colony_window_stat_mutations: "Inherited trait changes during colony evolution. Measures variation being generated, not whether new traits are fitter.",
    colony_window_speed_tiles_travelled: "Tiles moved while speed specialization was enabled. Compare with energy costs and food returns to assess its value.",
    colony_window_patch_food_offered: "Food the patch spawner attempted to supply. The demand-side baseline for whether patches are replenished.",
    colony_window_patch_food_placed: "Food actually deposited by the patch spawner. Can fall below offered supply if map placement is constrained.",
    colony_patch_supply_fraction: "Placed patch food divided by attempted supply. Below 1 means the environment did not place all requested food.",
    colony_mean_population: "Average number of couriers in active training colonies over the recent window. Pair with births/deaths to assess growth.",
    colony_feedings_per_1000_courier_ticks: "Feedings divided by living-courier time, scaled to 1,000 ticks. Normalizes feeding for colony size and duration.",
    colony_births_per_1000_colony_ticks: "Births divided by colony time, scaled to 1,000 ticks. Compares reproduction across different run lengths.",
    colony_feeding_stay_fraction: "Feeding-stay choices divided by opportunities. Tracks whether couriers remain to eat when they have the chance.",
    colony_mean_energy_gained: "Average energy gain measured in recent colony behavior. Compare with travel and maintenance costs to assess sustainability.",
    colony_mean_food_storage_ticks: "Average time food remains stored at the nest. Long storage can mean reserves or slow consumption, not necessarily better policy.",
    colony_teammate_food_fraction: "Fraction of observed food interaction attributed to teammates. Useful for cooperation, but not a substitute for delivered totals.",
    colony_mean_colony_age_at_birth: "Colony age when new members are born, averaged over births. Shows when reproduction occurs relative to colony maturity.",
    colony_mean_courier_age_at_death: "Courier age when death occurs, averaged over deaths. Survivors are omitted, so compare with active ages as well.",
    colony_mean_requested_distance: "Distance requested by speed-enabled movement actions on average; not the distance actually traveled or their energy cost.",
    terminal_rewards: "Number of terminal-reward observations reported at episode ends, not the sum or average of reward amounts.",
    episodes_ended: "Episodes completed or terminated in the update. Pair with decision count to distinguish short and long episodes.",
    baseline_loss: "Error of the multi-agent baseline/value estimator. A diagnostic for critic fitting, not evidence of better coordination.",
    local_elo: "Relative training-pool rating that depends on which opponents were sampled. Gains are not a fixed-opponent evaluation.",
    engine_steps: "Simulator ticks advanced in the update. A tick may involve multiple ant decisions; use with ant_decisions to assess throughput.",
    ant_decisions: "Policy actions produced across all ants in the update. Direct unit of experience production; not identical to engine ticks.",
    group_states: "Joint multi-agent states collected for group-based learning. Indicates the optimizer's group-experience volume.",
    group_states_per_second: "Group states processed per full update second. Useful for throughput scaling when group-size distributions are comparable.",
    gae_trajectory_count: "Number of colony trajectories or truncated fragments used for GAE in the committed PPO update.",
    gae_trajectory_turns_mean: "Mean observed colony-turn records per GAE fragment, pooled across all admitted collector shards.",
    gae_trajectory_turns_min: "Shortest observed GAE fragment in the PPO update.",
    gae_trajectory_turns_p10: "10th percentile of observed GAE fragment lengths, in colony turns.",
    gae_trajectory_turns_p50: "Median GAE fragment length in colony turns.",
    gae_trajectory_turns_p90: "90th percentile of observed GAE fragment lengths, in colony turns.",
    gae_trajectory_turns_max: "Longest observed GAE fragment in the PPO update.",
    gae_trajectory_terminal_fraction: "Fraction of GAE fragments ending in a real match outcome rather than a critic-bootstrap boundary.",
    rollout_shard_count: "Number of complete collector shards admitted to this PPO update.",
    rollout_shard_decisions_mean: "Mean actual ant decisions per admitted shard, including collection overshoot.",
    rollout_shard_decisions_max: "Largest actual ant-decision count in an admitted shard.",
    rollout_model_refresh_seconds: "Time spent updating rollout workers with the latest policy weights. Large overhead can offset adding collectors.",
    rollout_engine_step_seconds: "Time spent executing game simulation during collection. If dominant, increase simulation parallelism or reduce engine overhead.",
    rollout_learner_inference_seconds: "Time to compute learner actions during rollouts. High share suggests inference, batching or device limits.",
    overlap_seconds: "Measured time in which simulation collection and optimization run concurrently. Do not add it as a separate serial stage.",
    remote_policy_snapshot_seconds: "Time to acquire or load remote learner-policy snapshots. Large values can limit distributed collection efficiency.",
    remote_opponent_snapshot_seconds: "Time to acquire or load remote opponent snapshots. A snapshot bottleneck is separate from game-step time.",
    ppo_microbatches: "Number of subdivisions of PPO batches actually processed. More microbatches can reduce memory pressure but add overhead.",
    states_per_microbatch: "Training states per PPO microbatch. Larger batches improve amortization but can require more device memory.",
    actor_grad_norm: "Magnitude of gradients updating the action policy. Spikes may signal unstable updates; judge alongside losses and clipping.",
    group_grad_norm: "Magnitude of gradients for the group-policy component. Shows whether joint-policy parameters are receiving updates.",
    baseline_grad_norm: "Magnitude of gradients for the baseline/value component. Very large values can flag critic optimization instability.",
    policy_lag: "Difference in policy versions between collected experience and the current learner. High lag means increasingly stale on-policy data.",
    rss_mb: "Resident memory used by the trainer process, not all worker or GPU memory. Compare with job-level cgroup memory.",
    job_peak_memory_mb: "Highest recorded memory charged to the supervised job. Captures brief peaks missed by current-usage samples.",
    job_process_tasks: "Processes/threads counted in the supervised job. An unexpectedly high count can indicate oversubscription or worker churn.",
    job_cpu_quota_periods: "Cumulative CPU scheduling intervals counted by the job cgroup. Denominator for assessing how often quotas throttle.",
    job_cpu_quota_throttled_periods_pct: "Throttled quota periods divided by total periods × 100. Sustained high values suggest allocated CPUs are constraining work.",
    data_preparation_seconds: "Time converting collected experience to learner-ready tensors/batches. A high share suggests a CPU/data-pipeline bottleneck.",
    inference_seconds: "Time evaluating the policy network for actions. High time with low batch occupancy may indicate inefficient inference.",
    forward_seconds: "Time doing neural-network forward computation in training. Compare with backward to locate which part dominates GPU work.",
    backward_seconds: "Time computing gradients through the network. A high fraction suggests backpropagation dominates update costs.",
    optimizer_step_seconds: "Time applying gradients to update neural-network weights. Compare with backward and preparation to target optimization.",
    cpu_wait_seconds: "Time awaiting CPU-side input or synchronization. Large waits can leave the accelerator idle even when compute is available.",
    gpu_transfer_seconds: "Time moving training inputs/results between CPU and GPU. High share can indicate excess copies or small transfers.",
    network_transfer_seconds: "Time moving rollout experience or model data across machines. Compare with remote collector compute to assess overhead.",
    broker_queue_seconds: "Time experience spends queued between collectors and learner. High delays can increase policy lag or waste worker capacity.",
    serialization_seconds: "Time encoding/decoding experience or model data. High overhead can reduce benefits of remote collection.",
    checkpoint_seconds: "Elapsed time writing or saving model state. Spikes may indicate storage contention and disrupt update pacing.",
    checkpoint_write_time: "Seconds spent writing the committed Courier checkpoint. Spikes can indicate storage stalls rather than slower learning.",
    generation: "Training generation/round attached to the Courier checkpoint. Locates the measurement; is not an outcome metric.",
    ppo_profile_host_seconds: "Wall time of a profiled PPO update as observed by the host. Compare phase totals to expose unattributed overhead.",
    ppo_advantages_seconds: "Time computing advantage/return targets before PPO learning. Expensive advantage construction delays every update.",
    ppo_ordering_seconds: "Time ordering or shuffling PPO training examples. Large overhead suggests inefficient sample layout.",
    ppo_zero_grad_seconds: "Time clearing previous optimizer gradients. Unexpectedly high values may expose tensor/device overhead.",
    ppo_grouping_seconds: "Time forming grouped multi-agent PPO samples. High cost may indicate expensive grouping or varying sequence shapes.",
    ppo_data_preparation_seconds: "Time converting PPO minibatch inputs to tensors on the training device. A large share limits GPU utilization.",
    ppo_forward_loss_seconds: "Time running PPO networks and constructing policy/value losses. Compare with backward to pinpoint update cost.",
    ppo_loss_finite_check_seconds: "Time verifying computed losses contain no NaN or infinity. Significant time may indicate synchronization overhead.",
    ppo_backward_seconds: "Time backpropagating PPO losses into gradients. Often a major compute cost; compare across batch sizes.",
    ppo_gradient_processing_seconds: "Time modifying or clipping gradients before optimizer steps. Excessive cost reduces useful update throughput.",
    ppo_optimizer_step_seconds: "Time applying the PPO optimizer's weight updates. Contrast with backward to find parameter-update overhead.",
    ppo_parameter_finite_check_seconds: "Time checking parameters for NaN/infinity after PPO updates. Large values can expose safety-check synchronization cost.",
    ppo_gpu_stream_sync_seconds: "Time waiting for asynchronous GPU kernels/streams to complete. High values may expose poor overlap or hidden work.",
    ppo_minibatches: "Number of PPO minibatches processed per update. A count of optimization subdivisions, not a learning-quality score.",
    ppo_board_pixel_samples: "Volume of sampled board-image pixels processed by PPO. Larger values raise training compute and memory demand.",
    ppo_max_board_cells: "Largest board size (in cells) encountered in the PPO update. Helps explain outlier memory or processing costs.",
    ppo_unique_board_shapes: "Distinct board dimensions encountered in the PPO update. High variety can reduce the efficiency of fixed-shape batching.",
    evaluation_seconds: "Time spent assessing a policy outside rollout collection. This overhead should not be mistaken for optimizer or simulation time.",
    collector_count: "Number of collectors contributing measurements in the update. Pair with throughput to see whether adding collectors helped.",
    action_target: "Number of ant actions requested for the next rollout. Compare with actual ant_decisions to detect underfilled collection.",
    actor_max_weight_change: "Largest actor-policy parameter change during the reported optimizer update. Spikes can indicate abrupt policy shifts.",
    automatic_collector_allocation: "Indicates whether workload shares were assigned automatically among collectors; compare throughput before and after tuning.",
    births: "Birth events emitted by the trainer in the current update. Compare with deaths to assess net population change.",
    carried_matches: "Matches that remained in progress across update boundaries. Persistent matches reduce reset work but delay completed outcomes.",
    checkpoint_write_seconds: "Time saving the TinyBrains learner's durable checkpoint. Storage overhead can interrupt otherwise steady update throughput.",
    combat_exposed_ant_turns: "Ant-turn observations marked as exposed to combat. Numerator of combat_exposure_fraction; count rises with population and time.",
    collector_allocation_rebalanced: "Reports a collector workload-share adjustment. Compare subsequent throughput to see whether rebalancing was useful.",
    collector_critical_path_seconds: "Time taken by the slowest collector path in an update. Often constrains when the learner can use the batch.",
    collector_elapsed_spread_seconds: "Difference between fastest and slowest collector elapsed times. Large spread points to imbalance between workers.",
    collector_wait_seconds: "Time the learner waits for experience to become ready. Large waits indicate collector or transfer bottlenecks.",
    critic_max_weight_change: "Largest value-network parameter change during the update. Spikes can flag unstable critic training.",
    deaths: "Death events emitted by the trainer in this update. Compare with births and survival, not as a raw quality score.",
    gae_lambda: "Generalized Advantage Estimation decay used for this update. Values closer to 1 retain longer-horizon reward information.",
    learning_rate: "Actual optimizer step-size parameter in this update. Higher values change weights faster but may destabilize learning.",
    local_engine_actions_per_second: "Actions returned by local persistent simulation engines divided by the local collection wall time; useful CPU scaling signal.",
    local_engine_active_count: "Local engine slots actively collecting at this sample. Compare with requested slots to detect underutilized concurrency.",
    local_engine_count: "Local engine slots present in the pool, including slots not actively collecting. Not equivalent to simultaneous throughput.",
    local_engine_max_count: "Highest number of local engine slots observed in the reporting window. Helps explain memory peaks during tuning.",
    local_engine_retiring_count: "Local engines finishing work before retirement. Tuning down capacity may temporarily keep these slots alive.",
    local_engine_retired: "Local engine slots retired during the reporting window. Frequent retirements can mean unstable concurrency tuning.",
    local_engine_wall_seconds: "Elapsed wall-clock collection window for the local engine pool. Use with total actions for pool throughput.",
    local_engine_critical_seconds: "Duration of the longest/critical local engine contribution. Helps reveal the worker holding back batch completion.",
    local_engine_elapsed_spread_seconds: "Spread between local engine completion times. Large differences indicate load imbalance or variable simulation cost.",
    local_engine_cpu_seconds_total: "CPU seconds summed across all local simulation engines. Can exceed wall time because engines run in parallel.",
    local_engine_engine_step_seconds_sum: "Simulation-step times summed across overlapping local engines, not sequential update wall time.",
    local_engine_learner_inference_seconds_sum: "Learner action-inference time summed across local engines. Can exceed wall time when work overlaps.",
    local_engine_observation_encode_seconds_sum: "Observation-construction time summed across local engines. Useful for spotting expensive board encoding.",
    local_engine_opponent_inference_seconds_sum: "Opponent-action inference time summed across local engines. Distinguishes opponents from learner inference.",
    local_engine_result_processing_seconds_sum: "Post-step result-processing time summed across local engines. Large values can limit simulation scaling.",
    local_engine_rss_mb_total: "Sum of resident RAM used by local simulation engines. Compare with job RAM lease before increasing concurrency.",
    local_engine_tune_probing: "One when the local engine tuner is probing a different concurrency level. Evaluate sustained throughput before accepting it.",
    local_engine_tune_accepted: "One when the tuner accepted a concurrency adjustment. Compare throughput and memory before/after.",
    local_engine_tune_draining: "One when engines are being drained for resizing. Temporary throughput drops may be part of controlled retirement.",
    local_engine_tune_retired: "One when tuning completed an engine retirement. Repeated retirements may cause avoidable churn.",
    multi_ant_states: "State records containing multiple ant participants. Indicates how much group interaction the update exercised.",
    open_matches: "Matches still active at the reporting boundary. A backlog can delay outcome measurements despite ongoing experience collection.",
    peak_live_matches: "Maximum number of simultaneously active matches during the update. Relates concurrency to memory and CPU demand.",
    remote_collect_seconds: "Time spent executing remote rollout collection, separate from transfer and connection overhead.",
    remote_record_encode_seconds: "Time encoding remote experience records before transfer. High cost reduces effective remote throughput.",
    rollout_engine_cpu_cores: "Estimated busy CPU-core equivalents consumed by rollout simulation. Compare with allocated CPU slots.",
    rollout_engine_cpu_seconds: "CPU time consumed by rollout simulation. Multiple engines may accumulate more CPU seconds than wall time.",
    rollout_engine_cpu_seconds_total: "CPU seconds summed across all reported rollout engines. Useful to judge actual core use versus reserved capacity.",
    rollout_engine_rss_mb: "Resident RAM used by the simulation engine process. This is not total learner, worker or GPU memory.",
    rollout_inference_batches: "Number of policy-inference batches issued during collection. Many tiny batches can waste accelerator overhead.",
    rollout_inference_boards: "Total board observations submitted for inference. Compare with batches to evaluate effective batching.",
    rollout_inference_max_batch: "Largest number of boards in a single inference call. Shows realized batch size, not the configured maximum.",
    rollout_inference_mean_batch: "Average boards processed per inference batch. Small means may signal poor batching despite many concurrent ants.",
    rollout_observation_encode_seconds: "Time transforming game state into policy observations. High share indicates costly observation generation.",
    rollout_opponent_inference_seconds: "Time evaluating opponent policies during simulation. Can dominate in self-play against complex opponents.",
    rollout_result_processing_seconds: "Time assembling and storing results after engine steps. High share indicates post-simulation overhead.",
    terminal_groups: "Group trajectories ending naturally or terminally in the update. Helps distinguish completed experience from truncated groups.",
    transitions_without_final_observation: "Transitions lacking a final observation at termination. High counts may reduce reliability of bootstrapping.",
    transport_connect_seconds: "Time establishing a connection to a remote collector. Frequent setup costs can overwhelm short rollout requests.",
    transport_record_decode_seconds: "Time decoding returned remote experience records. Large values indicate parsing overhead on the learner.",
    transport_request_send_seconds: "Time sending rollout requests to remote workers. Separates upload overhead from remote computation.",
    transport_response_receive_seconds: "Time receiving responses from remote workers. High values can indicate large payloads or transfer limits.",
    truncated_groups: "Group trajectories cut short by a rollout boundary rather than normal termination. Need bootstrapping for valid PPO targets.",
});
const HUB_COLLECTOR_METRIC_SUFFIXES=Object.freeze({
    ant_decisions: "Ant actions this worker returned. A high count matters only if it was delivered within acceptable elapsed time.",
    engine_steps: "Simulator steps this worker completed. Compare with decisions to see how many actions each step produces.",
    action_target: "Actions assigned to this collector for the request. A large gap to actual decisions suggests underfilled work.",
    action_weight: "Current relative allocation weight for this collector; it sets requested work share, not measured throughput.",
    next_action_weight: "Workload weight planned for the next request after resource tuning. Compare subsequent decisions/s to assess it.",
    elapsed_seconds: "Worker's measured rollout duration. Denominator for its delivered decisions/s and engine steps/s when present.",
    rollout_engine_step_seconds: "Time this collector spent advancing simulated worlds. High share means simulation is its bottleneck.",
    learner_inference_seconds: "Time spent computing learner-policy actions. High share suggests model inference or batching limits.",
    roundtrip_seconds: "Request-to-response duration, including transmission AND worker computation. Not a network-only latency.",
    model_prepare_seconds: "Time preparing the policy snapshot for rollout. Frequent or slow preparation can waste collection capacity.",
    snapshot_cache_files: "Number of model snapshot files cached by the collector. Helps spot buildup or repeated model reloads.",
    snapshot_cache_bytes: "Size of cached model snapshots in bytes. Compare with worker RAM and storage headroom.",
    decisions_per_second: "Delivered ant decisions ÷ elapsed collection seconds (or roundtrip if elapsed is absent); collector throughput.",
    engine_steps_per_second: "Delivered simulation steps ÷ elapsed collection seconds (or roundtrip if absent); compare across workers.",
    rollout_inference_batches: "Number of inference calls submitted by this collector. Many small calls can make inference overhead dominant.",
    rollout_inference_boards: "Board observations processed by this collector's inference calls. Divide by batches to inspect batching.",
    rollout_inference_max_batch: "Largest number of boards passed in one inference call. Shows realized peak batching.",
    rollout_inference_mean_batch: "Average boards per inference call. Low values may explain poor device throughput despite high utilization.",
    rollout_engine_cpu_seconds: "CPU time used by this collector's game simulator. May exceed elapsed wall time when using several cores.",
    rollout_engine_cpu_cores: "Estimated CPU core equivalents busy in the collector's game engine; compare with its CPU lease.",
    rollout_engine_rss_mb: "Resident memory of this collector's simulation engine, excluding unrelated worker processes.",
    rollout_observation_encode_seconds: "Time building neural-network input observations from simulated boards. High share suggests encoding cost.",
    rollout_opponent_inference_seconds: "Time predicting opponent actions during self-play, separate from learner inference.",
    rollout_result_processing_seconds: "Time handling and packaging simulation results after game steps. High share limits experience throughput.",
    remote_collect_seconds: "Time the remote worker spent actually collecting experience. Contrast with transport overhead.",
    remote_record_encode_seconds: "Time converting collected experience into records before sending. High values suggest serialization cost.",
    transport_connect_seconds: "Time opening the remote-worker connection. Repeated setup can dominate very small requests.",
    transport_request_send_seconds: "Time transmitting rollout requests to this collector. Helps isolate upload overhead.",
    transport_response_receive_seconds: "Time receiving completed experience from this collector. Large responses can bottleneck throughput.",
    transport_record_decode_seconds: "Time decoding received experience for the learner. Measures post-transfer parsing cost.",
});
const HUB_LOCAL_ENGINE_METRIC_SUFFIXES=Object.freeze({
    actions: "Ant decisions generated by this persistent local engine slot. Compare with elapsed seconds for slot throughput.",
    elapsed_seconds: "Wall time spent on this engine slot's rollout work; denominator for its decisions/s.",
    retiring: "Indicates that this slot is finishing work before retirement; it should not be reused for a new episode.",
    cpu_seconds: "CPU time consumed by this local engine slot, which can exceed wall time with multithreading.",
    rss_mb: "Resident memory used by this engine slot. Adding slots multiplies memory demand.",
    inference_batches: "Policy-inference batches executed in this slot. Many tiny batches can waste inference overhead.",
    inference_mean_batch: "Average number of boards per inference call for this slot. Compare across slots for batching imbalance.",
    decisions_per_second: "Actions completed ÷ this slot's elapsed seconds; direct slot throughput for concurrency tuning.",
});
const HUB_GPU_METRIC_SUFFIXES=Object.freeze({
    busy_pct: "Sensor-reported fraction of time this physical GPU was busy. Includes other processes; high busy alone is not high training SPS.",
    used_vram_mb: "Total physical VRAM occupied by all processes. Use to assess headroom, not the managed job's allocated share.",
    temperature_c: "GPU-reported device temperature. Trends matter with power and load; limits depend on the device.",
    hotspot_temperature_c: "Hottest reported on-chip sensor. Can exceed average GPU temperature; compare with device-specific limits.",
    power_w: "Current physical GPU power draw. Indicates load, not energy attributable to this particular job.",
});
const HUB_BEES_PROCESS_METRIC_SUFFIXES=Object.freeze({
    processes:'Number of live processes attributed to this role.',
    threads:'Total live threads reported by sampled processes in this role.',
    thread_sample_processes:'Number of processes with successful thread-count samples.',
    cpu_sample_processes:'Number of processes with consecutive CPU-time samples.',
    switch_sample_processes:'Number of processes with consecutive context-switch samples.',
    cpu_cores:'User plus system CPU seconds divided by sampling interval seconds. One unit is one fully occupied logical CPU.',
    user_cores:'User-mode CPU seconds divided by the sampling interval.',
    system_cores:'Kernel-mode CPU seconds divided by the sampling interval.',
    voluntary_switches_per_second:'Voluntary context switches per second across threads present in consecutive samples. Typically indicates blocking or yielding.',
    involuntary_switches_per_second:'Involuntary context switches per second across threads present in consecutive samples. Indicates preemption; compare with CPU saturation.',
    rss_bytes:'Sum of resident memory across sampled processes. Shared pages may be counted more than once.',
    pss_bytes:'Proportional resident memory, apportioning shared pages among processes.',
    pss_processes:'Number of processes with available proportional-memory samples.',
});
const HUB_BEES_INFERENCE_METRIC_SUFFIXES=Object.freeze({
    mean_agents_per_request:'Agent decisions divided by inference requests received. Measures collector-side batching.',
    mean_agents_per_batch:'Agent decisions divided by executed batches. Measures GPU-side batching.',
    mean_batch_service_seconds:'Amortized elapsed inference service time per executed batch, including preparation and output handling.',
    agents_per_service_second:'Agent decisions divided by recorded service time. Not end-to-end training throughput.',
    mean_graph_replay_gpu_seconds:'Mean GPU event duration of sampled graph replays.',
    graph_replay_fraction:'Graph replays divided by replays, captures and eager executions.',
    graph_captures:'Cumulative actor graph captures.',
    graph_replays:'Cumulative actor graph replays.',
    graph_eager:'Cumulative eager graph-cache executions.',
    graph_failures:'Cumulative graph capture failures.',
    graph_entries:'Currently retained actor graph cache entries.',
    graph_snapshot_reuses:'Cumulative graph cache reuses across policy snapshot changes.',
    graph_evictions:'Cumulative actor graph cache evictions.',
    graph_memory_skips:'Cumulative graph captures skipped by the memory guard.',
    graph_capture_seconds:'Cumulative elapsed graph capture time.',
    graph_replay_gpu_seconds_sampled:'Sum of measured GPU replay durations for sampled replays.',
    graph_replay_samples:'Number of graph replays with measured GPU durations.',
    queue_depth:'Current number of pending inference requests.',
    request_decode_cpu_seconds:'Cumulative socket-reader thread CPU time deserializing requests.',
    request_queue_wait_wall_seconds:'Sum of elapsed asynchronous request time before owner dispatch, including admission and batch gathering.',
    async_request_samples:'Number of asynchronous requests included in queue-wait measurements.',
    async_reply_ready_wall_seconds:'Sum of asynchronous request times from queue admission until reply readiness, including refused replies; excludes socket delivery.',
    async_reply_samples:'Number of asynchronous replies timed by the GPU owner, including refusals and errors.',
    async_replies_over_100ms:'Number of asynchronous replies taking at least 100 ms to become ready.',
    async_replies_over_1s:'Number of asynchronous replies taking at least one second to become ready.',
    control_dispatch_wall_seconds:'Cumulative elapsed GPU-owner control operation time, including policy binding and snapshot activation.',
    control_dispatch_calls:'Number of owner control operations measured.',
    mean_request_queue_wait_seconds:'Average asynchronous request wait before owner dispatch, including batch gathering.',
    mean_async_reply_ready_seconds:'Average elapsed asynchronous request time until reply readiness, excluding socket delivery.',
    async_reply_over_100ms_fraction:'Fraction of timed asynchronous replies requiring at least 100 ms to become ready.',
    async_reply_over_1s_fraction:'Fraction of timed asynchronous replies requiring at least one second to become ready.',
    mean_control_dispatch_seconds:'Average elapsed GPU-owner control operation time.',
    reply_queue_wait_wall_seconds:'Cumulative logical reply wait before socket serialization; a frame containing multiple replies contributes once per logical reply.',
    reply_wire_frames:'Number of serialized socket reply frames, including batches of logical replies.',
    mean_reply_queue_wait_seconds:'Average logical reply time in the writer queue.',
    mean_reply_send_seconds:'Average socket sending time per logical reply.',
    mean_replies_per_wire_frame:'Number of logical replies per socket frame.',
    request_shared_bytes:'Cumulative request data bytes carried through shared memory.',
    request_shared_messages:'Number of request messages using shared memory.',
    graph_admission_skips:'Number of graph-cache admissions skipped under cache pressure.',
    reply_encode_cpu_seconds:'Cumulative socket-writer thread CPU time serializing replies.',
    merge_cpu_seconds:'Cumulative inference-owner CPU time merging request cohorts.',
    prepare_forward_cpu_seconds:'Cumulative inference-owner thread CPU time preparing and submitting actor execution.',
    output_wait_wall_seconds:'Cumulative elapsed time waiting for and decoding deferred GPU output.',
    output_wait_cpu_seconds:'Cumulative inference-owner CPU time during deferred output handling.',
    reply_split_cpu_seconds:'Cumulative CPU time splitting batch outputs into request replies.',
    reply_send_wall_seconds:'Cumulative elapsed socket-write time.',
    request_wire_bytes:'Cumulative serialized request payload bytes received.',
    reply_wire_bytes:'Cumulative serialized reply payload bytes sent.',
    request_messages:'Cumulative request messages received.',
    reply_messages:'Cumulative reply messages sent.',
    compact_requests:'Cumulative requests containing compact observation rows.',
    compact_agents:'Cumulative decisions in compact requests.',
    compact_observation_bytes:'Cumulative compact observation data bytes, excluding message metadata.',
    compact_observation_dense_bytes:'Dense-equivalent observation bytes for the same compact decisions.',
    compact_observation_saved_fraction:'One minus compact observation bytes divided by dense-equivalent bytes. Excludes message metadata.',
    gpu_allocator_allocated_bytes:'GPU tensor bytes currently allocated by the inference owner.',
    gpu_allocator_reserved_bytes:'GPU allocator reserved bytes, including cached allocations.',
    gpu_allocator_peak_bytes:'Peak GPU allocated bytes reported by the inference owner.',
    snapshot_fetches:'Cumulative policy snapshot fetches.',
    snapshot_reuses:'Cumulative policy snapshot reuses.',
    model_reuses:'Cumulative reused model instances.',
    snapshot_fetch_seconds:'Cumulative policy snapshot fetch time.',
    spare_models:'Currently retained spare model instances.',
});
function hubBeesDiagnosticMetricDescription(name) {
    if(name==='process_attributed_cpu_cores')return 'Sum of CPU core equivalents attributed to sampled live process roles. Processes that exited between samples are not included.';
    if(name==='process_sample_seconds')return 'Elapsed seconds between process-resource samples.';
    if(name==='local_reported_active_arenas')return 'Independent arenas reported by local collectors with recent telemetry; excludes remote arenas.';
    const role=/^process_(supervisor_child|learner_child|inference_child|collector_child|unity_player|supervisor|learner|inference|collector)_(.+)$/.exec(name);
    if(role&&Object.hasOwn(HUB_BEES_PROCESS_METRIC_SUFFIXES,role[2]))
        return role[1].replaceAll('_',' ')+': '+HUB_BEES_PROCESS_METRIC_SUFFIXES[role[2]];
    const inference=/^(shared|overflow)_inference_(.+)$/.exec(name);
    if(inference&&Object.hasOwn(HUB_BEES_INFERENCE_METRIC_SUFFIXES,inference[2]))
        return (inference[1]==='shared'?'Primary inference GPU: ':'Overflow inference GPU: ')+HUB_BEES_INFERENCE_METRIC_SUFFIXES[inference[2]];
    const runtime=/^runtime_(unity|communicator)_(.+)_(seconds|calls)_(per_second|processes)$/.exec(name);
    if(runtime) {
        const stage=runtime[1]+' '+runtime[2].replaceAll('_',' ');
        if(runtime[4]==='processes')return 'Number of live '+runtime[1]+' processes contributing consecutive samples for '+stage+'.';
        if(runtime[3]==='calls')return 'Total '+stage+' calls per wall-clock second across contributing processes.';
        return 'Sum of '+stage+' measured seconds per wall-clock second across contributing processes. '+(runtime[2].endsWith('_cpu')?'CPU-time rate, excluding blocked time.':'Elapsed-time rate, not CPU utilization; nested stages overlap.');
    }
    const collector=/^collector_(\d+)_(arenas_per_process|active_arenas|local_env_count|profile_.+)$/.exec(name);
    if(collector) {
        const suffix=collector[2];
        const lead='Local Bees collector '+collector[1]+': ';
        if(suffix==='arenas_per_process')return lead+'Independent Unity arenas hosted by each player process.';
        if(suffix==='active_arenas')return lead+'Current active independent arena population.';
        if(suffix==='local_env_count')return lead+'Current local Unity player process count.';
        if(suffix==='profile_mean_inference_wave_seconds')return lead+'Mean asynchronous inference wave latency in the reporting window.';
        return lead+'Rollout profile '+suffix.slice(8).replaceAll('_',' ')+' in the latest reported window. Concurrent stages may overlap.';
    }
    return null;
}
const HUB_BEES_ADDITIONAL_DESCRIPTIONS=Object.freeze({
    "ppo_optimizer_rows": "Rows processed across all PPO minibatches in the latest update, including repeated epochs.",
    "ppo_first_epoch_rows": "Rows included in full minibatches of the first PPO epoch; excludes the incomplete minibatch tail.",
    "ppo_total_buffer_experiences": "Cumulative experiences in completed PPO update buffers, before minibatch-tail exclusion.",
    "ppo_first_epoch_rows_per_update_second": "First-epoch rows divided by latest PPO update duration; excludes collection time.",
    "ppo_optimizer_rows_per_update_second": "All optimizer rows, including repeat epochs, divided by latest PPO update duration.",
    "ppo_first_epoch_rows_per_wall_second": "Cumulative first-epoch rows divided by elapsed training wall time, including collection and waits.",
    "ppo_optimizer_rows_per_wall_second": "Cumulative optimizer rows including repeated epochs divided by elapsed training wall time.",
    "ppo_buffer_experiences_per_wall_second": "Cumulative completed PPO buffer experiences divided by elapsed training wall time.",
    "gradient_noise_sample_update": "PPO update index at which the fixed-weight gradient-noise probe was sampled.",
    "gradient_noise_probe_rows": "Rows sampled with replacement in each gradient-noise probe draw.",
    "gradient_noise_probe_draws": "Independent minibatch draws used to estimate gradient variability at fixed weights.",
    "gradient_noise_minibatch_rows": "Configured PPO minibatch size used to normalize the noise-to-signal estimate.",
    "gradient_noise_sample_age_seconds": "Wall-clock age of the most recent gradient-noise sample.",
    "wan_accepted_learning_and_other_steps_total": "Cumulative accepted remote steps, including learning and non-learning steps.",
    "wan_accepted_stale_steps_total": "Cumulative accepted remote steps classified as stale relative to the learner policy.",
    "wan_consumed_stale_steps_total": "Cumulative stale remote steps consumed by the learner.",
    "wan_discarded_stale_steps_total": "Cumulative stale remote steps discarded before learning.",
    "wan_ppo_delivered_steps_total": "Cumulative remote steps delivered to the PPO learning path.",
    "curriculum_stage": "Currently scheduled curriculum stage index; individual arenas may replay earlier stages.",
    "curriculum_current_steps": "Accumulated steps attributed to the current curriculum stage.",
    "curriculum_replay_steps": "Accumulated steps attributed to replay of earlier curriculum stages.",
    "curriculum_previous_stage_steps": "Accumulated steps attributed to previously scheduled curriculum stages.",
    "curriculum_replay_target_fraction": "Configured fraction of experience targeted for earlier-stage replay.",
    "curriculum_replay_probability": "Current probability of choosing a replay scenario when starting a battle.",
    "curriculum_actual_replay_fraction": "Measured fraction of curriculum experience attributed to replay scenarios.",
    "policy_lag_counts_update": "PPO update index associated with the reported experience-age histogram.",
    "policy_lag_probe_update": "PPO update index at which the fixed-weight policy-lag probe was sampled.",
    "policy_lag_unlimited": "1 when policy-lag expiry is disabled; 0 when a finite limit applies.",
    "policy_lag_limit_updates": "Maximum permitted policy-version lag in learner updates; interpret alongside the unlimited flag.",
    "draw_count": "Number of completed training battles ending in a draw, excluding timeouts.",
    "timeout_count": "Number of completed training battles ending at the episode time limit.",
    "ppo_cpu_preparation_seconds": "Latest PPO update time attributed to CPU preparation.",
    "ppo_gpu_wait_seconds": "Latest PPO update time attributed to waiting for GPU work.",
    "ppo_gpu_phase_seconds": "Latest PPO update time attributed to GPU phases; not GPU utilization.",
    "ppo_device_cache_copy_seconds": "Time copying PPO cache data to the training device.",
    "ppo_group_cache_copy_seconds": "Time copying grouped multi-agent cache data.",
    "ppo_secondary_plan_prefetch_wait_seconds": "Time waiting for prefetched secondary-GPU minibatch plans.",
    "ppo_fixed_cache_bytes": "Bytes occupied by the fixed PPO tensor cache.",
    "ppo_gpu_fixed_cache_bytes": "Bytes of fixed PPO cache resident on GPU.",
    "ppo_group_cache_bytes": "Bytes occupied by grouped multi-agent cache.",
    "ppo_gpu_group_cache_bytes": "Bytes of grouped multi-agent cache resident on GPU.",
    "ppo_peak_workspace_bytes": "Peak measured PPO workspace size in bytes.",
    "ppo_gpu_cache_reserve_bytes": "GPU memory reserve used by PPO cache admission.",
    "ppo_secondary_admission_budget_bytes": "Memory budget used to admit secondary-GPU PPO work.",
    "ppo_secondary_inference_growth_reserve_bytes": "Secondary GPU memory reserved for inference growth.",
    "ppo_secondary_optimizer_state_transfer_bytes": "Bytes of optimizer state transferred to the secondary GPU.",
    "ppo_secondary_optimizer_state_skipped_bytes": "Bytes of optimizer-state transfers avoided by reuse.",
    "ppo_secondary_optimizer_gradient_transfer_bytes": "Bytes transferred for secondary optimizer gradients.",
    "ppo_secondary_plan_prefetch_staged_bytes": "Bytes staged by secondary-GPU plan prefetch.",
    "ppo_secondary_share": "Reported share of PPO work assigned to the secondary GPU (source-reported integer).",
    "ppo_secondary_minibatches": "Minibatches processed by the secondary GPU.",
    "ppo_secondary_attempts": "Attempts to dispatch PPO work to the secondary GPU.",
    "ppo_secondary_rows": "Rows processed by the secondary GPU.",
    "ppo_secondary_resident_rows": "PPO rows resident on the secondary GPU.",
    "ppo_secondary_resident_bytes": "Bytes resident in secondary-GPU PPO data.",
    "ppo_secondary_plan_prefetch_hits": "Secondary-GPU plan prefetch hits.",
    "ppo_secondary_plan_prefetch_misses": "Secondary-GPU plan prefetch misses.",
    "ppo_secondary_busy": "Secondary-GPU admission attempts rejected because the device was busy.",
    "ppo_secondary_memory_rejections": "Secondary-GPU work rejected by memory admission.",
    "ppo_secondary_forward_oom": "Secondary-GPU forward computations reporting out-of-memory.",
    "ppo_secondary_value_batches": "Value-network batches processed by the secondary GPU.",
    "ppo_secondary_value_rows": "Value-network rows processed by the secondary GPU.",
    "ppo_secondary_shrunk_minibatches": "Secondary-GPU minibatches reduced in size to fit admission constraints.",
    "wan_policy_epoch": "Current broker policy epoch identifier.",
    "wan_policy_cycle": "Current broker policy cycle counter.",
    "wan_topology_epoch": "Current broker actor-topology epoch identifier.",
    "wan_pending_remote_experiences": "Remote experiences waiting for learner admission.",
    "wan_poca_staged_experiences": "Experiences staged for MA-POCA processing.",
    "wan_poca_preparing_experiences": "Experiences currently being prepared for MA-POCA.",
    "wan_poca_value_input_ready": "Reported MA-POCA value-input readiness counter.",
    "wan_poca_update_buffer_experiences": "Experiences currently held in the MA-POCA update buffer.",
    "wan_pending_remote_experience_limit": "Configured limit on pending remote experiences.",
    "wan_broker_backpressure_total": "Cumulative broker backpressure events.",
    "wan_upload_decoder_capacity": "Capacity of the upload decoding path.",
    "wan_upload_decoder_waits_total": "Cumulative waits for upload decoder capacity.",
    "wan_duplicate_uploads_total": "Cumulative duplicate uploads detected by the broker.",
    "wan_upload_rejected_queue_full_total": "Cumulative uploads rejected because the queue was full.",
    "wan_upload_rejected_pending_full_total": "Cumulative uploads rejected because pending-experience capacity was full.",
    "wan_upload_rejected_body_budget_total": "Cumulative uploads rejected because buffered request-body capacity was exhausted.",
    "wan_upload_buffered_body_bytes": "Bytes of upload request bodies currently buffered.",
    "wan_upload_buffered_body_limit_bytes": "Maximum permitted buffered upload-body bytes.",
    "wan_experience_pool_enabled": "1 when the shared experience pool is enabled; otherwise 0.",
    "wan_experience_pool_queued_bytes": "Bytes currently queued in the shared experience pool.",
    "wan_experience_pool_capacity_bytes": "Configured shared experience pool capacity in bytes.",
    "wan_experience_pool_headroom_bytes": "Reported remaining pool memory headroom in bytes.",
    "wan_experience_pool_reserve_bytes": "Memory held in reserve by the experience pool.",
    "wan_experience_pool_queued_steps": "Experience steps currently queued in the pool.",
    "wan_experience_pool_handoff_steps": "Experience steps in the current learner handoff.",
    "wan_experience_pool_handoff_target_steps": "Target experience count for learner handoff.",
    "wan_experience_pool_local_frames": "Local experience frames currently tracked by the pool.",
    "wan_experience_pool_local_frame_capacity": "Capacity for local experience frames.",
    "wan_experience_pool_memory_pressure": "Reported experience-pool memory-pressure indicator.",
    "wan_upload_rejected_pool_full_total": "Cumulative upload rejections caused by a full experience pool."
});
const HUB_SHIP_TRAINING_DESCRIPTIONS=Object.freeze({
    "ships": "Tracked ship instances of this type in completed battles, including spawned ships.",
    "survivors": "Tracked ships not destroyed, including successful warp exits.",
    "shots": "Shots fired by this ship type in completed battles.",
    "hits": "Distinct root projectiles fired by this type that inflicted enemy damage; multi-target damage counts once.",
    "completed_shots": "Root projectiles of this type with resolved outcomes; excludes in-flight shots.",
    "near_misses": "Resolved projectiles of this type that passed within two Unity units of an enemy without hitting.",
    "damage_dealt": "Actual health damage inflicted on enemies by this type.",
    "damage_received": "Actual health damage received by this type, including friendly fire and hazards.",
    "matches": "Completed battles in which at least one ship of this type participated.",
    "wins": "Faction victories in battles in which this type participated; counted once per battle.",
    "hit_rate": "Unique damaging root projectiles divided by shots fired by this type.",
    "near_miss_rate": "Near misses divided by resolved projectiles of this type.",
    "survival_rate": "Non-destroyed ships divided by tracked ships of this type; includes successful warp exits.",
    "mean_observed_lifetime_seconds": "Average simulation time from registration to death, exit or episode end; surviving ships are censored, not treated as deaths.",
    "win_rate": "Faction wins divided by battles containing this type, including draws and timeouts in the denominator; not individual ship contribution.",
    "mean_aim_error_deg": "Mean requested aim error at independently aimed turret firing events for this type, in degrees."
});
const HUB_FACTION_ADDITIONAL_DESCRIPTIONS=Object.freeze({
    "wins": "Faction victories in the observation interval.",
    "losses": "Opposing faction victories in the observation interval; excludes draws and timeouts.",
    "requested_aim_samples": "Valid requested-aim observations during policy decisions.",
    "mean_intercept_error_deg": "Mean angular error between actual projectile launch and a reachable predicted target-center intercept, in degrees.",
    "intercept_within_5_rate": "Reachable intercept samples within five degrees of the launch direction divided by all reachable intercept samples.",
    "no_reachable_center_intercept_rate": "Fraction of sampled launches with enemies present but no reachable target-center intercept within projectile range.",
    "known_enemy_aim_change_rate": "Fresh aim selections divided by valid requested-aim samples when an enemy is known.",
    "held_aim_rate": "Retained aim selections divided by valid requested-aim samples.",
    "known_enemy_rate": "Policy decisions with a known enemy divided by all recorded policy decisions.",
    "mean_requested_aim_error_deg": "Mean angle between requested aim and the nearest visible enemy bearing during policy decisions, including non-firing decisions.",
    "requested_aim_within_5_rate": "Fraction of valid requested-aim samples within five degrees of the nearest visible enemy bearing.",
    "requested_aim_within_15_rate": "Fraction of valid requested-aim samples within fifteen degrees of the nearest visible enemy bearing.",
    "requested_aim_within_30_rate": "Fraction of valid requested-aim samples within thirty degrees of the nearest visible enemy bearing.",
    "nearest_known_enemy_within_nominal_range_rate": "Fraction of sampled turret decisions with the nearest known enemy within nominal turret center range; not a predicted hit probability."
});
const HUB_GRADIENT_DESCRIPTIONS=Object.freeze({
    "noise_scale": "Estimated row count at which sampling noise and gradient signal have equal magnitude; probe rows × variance / corrected squared signal. Approximate for correlated trajectories.",
    "noise_to_signal": "Estimated gradient-noise scale divided by configured minibatch size; above 1 suggests noise dominates at that size.",
    "signal_resolved": "1 when the probe produces a positive, finite usable signal estimate; 0 otherwise. Unresolved scale is omitted.",
    "probe_variance": "Sample variance of gradient vectors across fixed-weight minibatch draws (sum over parameters).",
    "signal_squared": "Squared norm of the estimated mean gradient after subtracting finite-sample variance bias; may be negative."
});
const HUB_LAG_DESCRIPTIONS=Object.freeze({
    "accepted_total": "Cumulative accepted experience steps",
    "delivered_total": "Cumulative experience steps delivered for learning",
    "discarded_total": "Cumulative experience steps discarded",
    "ppo_experiences": "Experiences in the sampled PPO update buffer",
    "probe_rows": "Rows sampled for the fixed-weight policy-lag probe",
    "probe_components": "Valid action log-probability components used in the probe",
    "sampled_kl": "Mean old minus current action log probability on sampled valid components; a sampled KL estimate that can be negative",
    "clip_fraction": "Fraction of sampled action ratios outside PPO clipping bounds",
    "effective_clip_fraction": "Fraction of sampled action ratios outside clipping bounds in the advantage-dependent direction that activates clipping",
    "gradient_cosine": "Cosine similarity of the sampled actor gradient to the age-zero gradient; negative means opposing directions",
    "aim_circular_variance": "Mean circular variance of sampled aim distributions; higher means less concentrated",
    "aim_change_probability": "Mean probability of selecting the change-aim action in the sampled policy",
    "aim_probe_slots": "Number of aim slots included in the probe"
});
const HUB_LAG_COLLECTOR_DESCRIPTIONS=Object.freeze({
    "pending_expired": "Pending experience expired under the policy-lag limit.",
    "unfinished_reset": "Unfinished collector experience discarded by an arena reset.",
    "queue_flushed": "Queued collector experience discarded when flushing the queue.",
    "upload_rejected": "Collector experience rejected during upload.",
    "completed_expired": "Completed collector experience expired before delivery.",
    "enqueue_aborted": "Collector experience discarded when enqueueing was aborted."
});
const HUB_COLLECTOR_ADDITIONAL_DESCRIPTIONS=Object.freeze({
    "local_shared_upload_requests_total": "Cumulative uploads using local shared memory.",
    "local_shared_upload_bytes_total": "Cumulative bytes uploaded through local shared memory.",
    "local_scatter_upload_requests_total": "Cumulative uploads using scatter descriptors.",
    "local_mailbox_upload_requests_total": "Cumulative uploads using the local mailbox path.",
    "local_slab_upload_requests_total": "Cumulative uploads using shared slabs.",
    "collector_storage_pool_slots": "Current collector storage pool slot count.",
    "collector_storage_pool_reuses_total": "Cumulative storage pool slot reuses.",
    "collector_storage_spills_total": "Cumulative allocations spilling outside the collector storage pool.",
    "collector_storage_quarantined_slots": "Storage slots currently quarantined from reuse.",
    "collector_observation_retained_rows_total": "Cumulative observation rows retained by the collector.",
    "collector_observation_segmented_rows_total": "Cumulative observation rows retained in segments.",
    "collector_observation_consolidated_rows_total": "Cumulative observation rows consolidated into contiguous storage.",
    "collector_observation_segmented_bytes_total": "Cumulative bytes of segmented observations.",
    "upload_deferred_batches": "Upload batches currently deferred.",
    "upload_deferred_batches_total": "Cumulative upload-batch deferrals.",
    "upload_blocked_workers": "Workers currently blocked on upload capacity.",
    "upload_blocked_worker_seconds_total": "Cumulative worker-seconds blocked on upload capacity; concurrent workers add together.",
    "experience_pool_headroom_bytes": "Available experience-pool memory headroom.",
    "experience_pool_reserve_bytes": "Experience-pool reserved memory.",
    "experience_pool_blocked_workers": "Workers currently blocked on experience-pool capacity.",
    "experience_pool_blocked_worker_seconds_total": "Cumulative worker-seconds blocked on experience-pool capacity.",
    "profile_action_prepare_dispatch_worker_seconds": "Sum of worker time spent preparing and dispatching actions in the reported window.",
    "profile_action_prepare_dispatch_worker_count": "Number of measured worker action preparation/dispatch events in the window.",
    "profile_upload_only_collector_wait_seconds": "Collector wait time attributable only to upload in the reported window.",
    "profile_sampled_upload_blocked_ready_worker_wait_seconds": "Sampled worker wait time when ready work was blocked by upload capacity.",
    "profile_sampled_inference_pending_worker_wait_seconds": "Sampled worker wait time with inference requests pending.",
    "env_count": "Configured environment count for this collector.",
    "completed_unity_steps_total": "Cumulative Unity steps completed by this collector.",
    "accepted_steps_total": "Cumulative collector steps accepted by the broker.",
    "learner_consumed_steps_total": "Cumulative collector steps consumed by the learner.",
    "upload_pending_batches": "Upload batches waiting to be sent.",
    "upload_inflight_requests": "Upload requests currently in flight.",
    "raw_upload_requests_total": "Cumulative uncompressed upload requests.",
    "compressed_upload_requests_total": "Cumulative compressed upload requests.",
    "upload_serialized_bytes_total": "Cumulative serialized upload payload bytes before wire compression.",
    "upload_wire_bytes_total": "Cumulative upload payload bytes sent over the transport."
});
const HUB_INFERENCE_ADDITIONAL_DESCRIPTIONS=Object.freeze({
    "graph_policy_discards": "Captured graphs discarded when their policy is retired.",
    "graph_pressure_trims": "Graph-cache trims triggered by device memory pressure.",
    "graph_budget_bytes": "Configured GPU memory budget for inference graphs.",
    "graph_min_free_bytes": "Minimum free GPU memory reserved when admitting graphs.",
    "graph_entry_limit": "Maximum admitted graph-cache entries.",
    "graph_candidate_entries": "Graph shapes currently tracked as capture candidates.",
    "graph_capture_busy_skips": "Graph captures skipped because inference was busy.",
    "host_plan_cpu_seconds": "Cumulative CPU time building host-side inference batch plans.",
    "native_plan_batches": "Batches prepared through the native planning path.",
    "native_plan_agents": "Agents prepared through the native planning path.",
    "native_plan_fallback_batches": "Batches falling back from native planning.",
    "work_coalesced_requests": "Requests merged into coalesced inference work.",
    "work_coalesced_agents": "Agents included in coalesced inference work.",
    "direct_action_dma_rows": "Action rows delivered through direct device-to-host DMA.",
    "direct_action_dma_bytes": "Action bytes delivered through direct DMA.",
    "staged_shared_action_rows": "Action rows staged through shared-memory output instead of direct DMA.",
    "mapped_observation_rows": "Observation rows supplied through mapped memory.",
    "mapped_observation_bytes": "Observation bytes supplied through mapped memory.",
    "direct_mapped_plan_batches": "Inference batches using direct mapped observation plans.",
    "direct_mapped_plan_agents": "Agents using direct mapped observation plans.",
    "direct_sparse_observation_rows": "Sparse observation rows consumed directly by the inference path.",
    "direct_mapped_source_bytes": "Source observation bytes consumed through direct mapped access.",
    "policy_fence_wait_wall_seconds": "Cumulative measured wall time: waiting for policy-version synchronization.",
    "policy_fence_wait_count": "Number of measured events: waiting for policy-version synchronization.",
    "mean_policy_fence_wait_seconds": "Mean wall time per measured event: waiting for policy-version synchronization.",
    "device_completion_wall_seconds": "Cumulative measured wall time: waiting for device completion.",
    "device_completion_count": "Number of measured events: waiting for device completion.",
    "mean_device_completion_seconds": "Mean wall time per measured event: waiting for device completion.",
    "dispatch_capacity_wait_wall_seconds": "Cumulative measured wall time: waiting for inference dispatch capacity.",
    "dispatch_capacity_wait_count": "Number of measured events: waiting for inference dispatch capacity.",
    "mean_dispatch_capacity_wait_seconds": "Mean wall time per measured event: waiting for inference dispatch capacity.",
    "batch_assembly_wall_seconds": "Cumulative measured wall time: assembling inference batches.",
    "batch_assembly_count": "Number of measured events: assembling inference batches.",
    "mean_batch_assembly_seconds": "Mean wall time per measured event: assembling inference batches.",
    "preparation_start_wait_wall_seconds": "Cumulative measured wall time: waiting for batch preparation to start.",
    "preparation_start_wait_count": "Number of measured events: waiting for batch preparation to start.",
    "mean_preparation_start_wait_seconds": "Mean wall time per measured event: waiting for batch preparation to start.",
    "device_submission_queue_wall_seconds": "Cumulative measured wall time: waiting in the device submission queue.",
    "device_submission_queue_count": "Number of measured events: waiting in the device submission queue.",
    "mean_device_submission_queue_seconds": "Mean wall time per measured event: waiting in the device submission queue.",
    "device_lease_wait_wall_seconds": "Cumulative measured wall time: waiting for an inference device lease.",
    "device_lease_wait_count": "Number of measured events: waiting for an inference device lease.",
    "mean_device_lease_wait_seconds": "Mean wall time per measured event: waiting for an inference device lease.",
    "device_launch_wall_seconds": "Cumulative measured wall time: launching device work.",
    "device_launch_count": "Number of measured events: launching device work.",
    "mean_device_launch_seconds": "Mean wall time per measured event: launching device work.",
    "device_lease_release_wall_seconds": "Cumulative measured wall time: releasing an inference device lease.",
    "device_lease_release_count": "Number of measured events: releasing an inference device lease.",
    "mean_device_lease_release_seconds": "Mean wall time per measured event: releasing an inference device lease.",
    "completion_queue_wait_wall_seconds": "Cumulative measured wall time: waiting in the completion queue.",
    "completion_queue_wait_count": "Number of measured events: waiting in the completion queue.",
    "mean_completion_queue_wait_seconds": "Mean wall time per measured event: waiting in the completion queue.",
    "batches": "Cumulative inference batches executed.",
    "requests": "Cumulative inference requests served.",
    "agents": "Cumulative agent observations processed for inference.",
    "forward_seconds": "Cumulative measured policy forward time in seconds.",
    "policy_loads": "Cumulative policy-model loads.",
    "active_policy_versions": "Number of active policy versions currently retained.",
    "clients": "Number of connected inference clients.",
    "sample_age_seconds": "Wall-clock age of the latest inference telemetry sample.",
    "refusals": "Cumulative inference admission refusals.",
    "collectors": "Number of collectors using the overflow inference service."
});
const HUB_PPO_GRAPH_DESCRIPTIONS=Object.freeze({
    "graph_full_captures": "Full PPO graph captures",
    "graph_full_replays": "Full PPO graph replays",
    "graph_adam_captures": "Adam optimizer graph captures",
    "graph_adam_replays": "Adam optimizer graph replays",
    "graph_layout_skips": "Graph attempts skipped because the tensor layout was unsuitable",
    "graph_memory_skips": "Graph attempts skipped by memory admission",
    "dual_graph_captures": "Dual-GPU PPO graph captures",
    "dual_graph_replays": "Dual-GPU PPO graph replays"
});
const HUB_EVAL_DESCRIPTIONS=Object.freeze({
    "success_rate": "Candidate successes divided by all evaluated trials; for Bees and TinyBrains this is wins divided by matches.",
    "win_rate": "Candidate wins divided by all evaluated matches, including draws and timeouts.",
    "win_count": "Number of candidate wins.",
    "loss_count": "Number of candidate losses.",
    "draw_count": "Number of drawn evaluation matches.",
    "timeout_count": "Number of evaluation matches reaching the time or step limit.",
    "timeout_rate": "Timed-out matches divided by all evaluated matches.",
    "match_count": "Number of evaluated matches; denominator for outcome rates.",
    "score_rate": "Wins plus half of draws divided by all evaluated games.",
    "mean_placement": "Mean final finishing position across evaluated games; lower is better.",
    "top_half_rate": "Fraction of evaluated games ending in the top half of the standings.",
    "trials": "Number of completed evaluation trials.",
    "gpu_strength_backend": "Indicator of whether the GPU strength backend was used.",
    "survival_rate": "Fraction of evaluation trials in which the candidate survives."
});
function hubAdditionalBeesDescription(name) {
    if(Object.hasOwn(HUB_BEES_ADDITIONAL_DESCRIPTIONS,name))return HUB_BEES_ADDITIONAL_DESCRIPTIONS[name];
    const ship=/^(bee|human)_ship_([a-z]+)_(.+)$/.exec(name);
    if(ship&&Object.hasOwn(HUB_SHIP_TRAINING_DESCRIPTIONS,ship[3]))
        return ship[1]+' '+ship[2]+' training: '+HUB_SHIP_TRAINING_DESCRIPTIONS[ship[3]];
    const faction=/^(bee|human)_(.+)$/.exec(name);
    if(faction&&Object.hasOwn(HUB_FACTION_ADDITIONAL_DESCRIPTIONS,faction[2]))
        return faction[1]+' training: '+HUB_FACTION_ADDITIONAL_DESCRIPTIONS[faction[2]];
    const entropy=/^policy_entropy_(movement|aiming|firing|special_abilities|communication)$/.exec(name);
    if(entropy)return 'Mean policy entropy for '+entropy[1].replaceAll('_',' ')+' actions. Higher values indicate a less concentrated action distribution; compare within the same action group.';
    const gradient=/^(actor|critic)_gradient_(.+)$/.exec(name);
    if(gradient&&Object.hasOwn(HUB_GRADIENT_DESCRIPTIONS,gradient[2]))
        return gradient[1]+' gradient: '+HUB_GRADIENT_DESCRIPTIONS[gradient[2]];
    const ppo=/^ppo_(total_)?(.+)$/.exec(name);
    if(ppo) {
        if(Object.hasOwn(HUB_PPO_GRAPH_DESCRIPTIONS,ppo[2]))
            return HUB_PPO_GRAPH_DESCRIPTIONS[ppo[2]]+(ppo[1]?' accumulated over this job.':' in the latest PPO update.');
        if(ppo[1]&&Object.hasOwn(HUB_BEES_ADDITIONAL_DESCRIPTIONS,'ppo_'+ppo[2]))
            return 'Job cumulative: '+HUB_BEES_ADDITIONAL_DESCRIPTIONS['ppo_'+ppo[2]].replace(/^Latest PPO update /,'PPO update ');
    }
    const collector=/^collector_(\d+)_(.+)$/.exec(name);
    if(collector&&Object.hasOwn(HUB_COLLECTOR_ADDITIONAL_DESCRIPTIONS,collector[2]))
        return 'Collector '+collector[1]+': '+HUB_COLLECTOR_ADDITIONAL_DESCRIPTIONS[collector[2]];
    const inference=/^(shared|overflow)_inference_(.+)$/.exec(name);
    if(inference&&Object.hasOwn(HUB_INFERENCE_ADDITIONAL_DESCRIPTIONS,inference[2]))
        return (inference[1]==='shared'?'Primary':'Overflow')+' inference: '+HUB_INFERENCE_ADDITIONAL_DESCRIPTIONS[inference[2]];
    const event=/^policy_lag_collector_(.+)_total$/.exec(name);
    if(event&&Object.hasOwn(HUB_LAG_COLLECTOR_DESCRIPTIONS,event[1]))
        return 'Cumulative collector policy-lag losses: '+HUB_LAG_COLLECTOR_DESCRIPTIONS[event[1]];
    const duration=/^policy_lag_(collector_)?duration_(\d+_\d+|\d+_plus|unknown)_(?:(accepted|delivered|discarded)_)?total$/.exec(name);
    const bucketLabel=b=>b==='unknown'?'unknown age':b.endsWith('_plus')?b.replace('_plus',' or more'):b.replace('_','–');
    if(duration)return 'Cumulative '+(duration[1]?'collector-discarded':duration[3])+' experience steps in the '+bucketLabel(duration[2])+' seconds duration bucket.';
    const lag=/^policy_lag_(\d+_\d+|\d+_plus|\d+|unknown)_(.+)$/.exec(name);
    if(lag&&Object.hasOwn(HUB_LAG_DESCRIPTIONS,lag[2]))
        return HUB_LAG_DESCRIPTIONS[lag[2]]+' in the '+bucketLabel(lag[1])+' learner-update age bucket.';
    return null;
}
function hubEvaluationMeasureDescription(measure) {
    if(Object.hasOwn(HUB_EVAL_DESCRIPTIONS,measure))return HUB_EVAL_DESCRIPTIONS[measure];
    const player=/^(score_rate|mean_placement|top_half_rate|trials)_(2|4|6)p$/.exec(measure);
    if(player)return player[2]+'-player games: '+HUB_EVAL_DESCRIPTIONS[player[1]];
    const side=/^(bee|human)_(.+)$/.exec(measure);
    if(side) {
        if(Object.hasOwn(HUB_EVAL_DESCRIPTIONS,side[2]))return side[1]+' candidate faction: '+HUB_EVAL_DESCRIPTIONS[side[2]];
        const type=/^([a-z]+)_(hits_per_shot|hits|shots|matches|wins|win_rate|losses|draws|timeouts)$/.exec(side[2]);
        if(type) {
            const meaning={hits_per_shot:'Damage-hit events divided by shots; may exceed one when a shot damages multiple enemies.',hits:'Damage-hit events attributed to this ship type.',shots:'Shots fired by this ship type.',matches:'Evaluated matches containing this ship type.',wins:'Candidate faction victories in matches containing this ship type.',win_rate:'Candidate faction wins divided by evaluated matches containing this ship type.',losses:'Candidate faction losses in matches containing this ship type.',draws:'Drawn matches containing this ship type.',timeouts:'Timed-out matches containing this ship type.'};
            return side[1]+' '+type[1]+': '+meaning[type[2]];
        }
    }
    return null;
}
function hubMetricDescription(name,units=[]) {
    const additional=hubAdditionalBeesDescription(name);
    if(additional)return additional;
    const beesDiagnostic=hubBeesDiagnosticMetricDescription(name);
    if(beesDiagnostic)return beesDiagnostic;
    if(name==='training_completed_episodes')return 'Cumulative number of completed training episodes, including wins, draws and timeouts, across all configured simulation sources. Use to judge the amount of experience and outcome sample size.';
    if(name==='mean_episode_duration_seconds')return 'Total duration of completed training episodes divided by their count, in simulation seconds. Use to detect faster victories or prolonged fights.';
    const faction=/^(bee|human)_(.+)$/.exec(name);
    if(faction) {
        const side=faction[1]==='bee'?'Bee':'Human';
        const death=/^(enemy|friendly_fire|static_obstacle_wall|collision_asteroid|self|other|total)_(deaths|death_share)$/.exec(faction[2]);
        if(death) {
            const causes={enemy:'enemy damage',friendly_fire:'damage from another allied ship',
                static_obstacle_wall:'static obstacles or map borders',collision_asteroid:'collision asteroids',
                self:'self-inflicted destruction',other:'other or unattributed causes',total:'all causes'};
            return side+' training: '+(death[2]==='deaths'?'Number':'Fraction')+
                ' of ship deaths from '+causes[death[1]]+' in completed episodes in the observation interval. Includes spawned ships; excludes successful warp returns and living ships.';
        }
        const definitions={
            win_rate:'Wins divided by all completed episodes, including draws and timeouts. Tracks combat success during training, not fixed-opponent performance.',
            shots_per_episode:'Shots fired divided by completed episodes with recorded shot counts. Indicates firing frequency; compare with hit rate to distinguish accuracy from volume.',
            hit_rate:'Unique damaging root projectiles divided by shots fired in episodes with valid hit accounting. Measures firing accuracy without counting multiple damage events as multiple hits.',
            hits_per_shot:'Damage hits per firing action in legacy recordings; may exceed one due to splash damage. Not a true hit probability.',
            miss_rate:'Missed projectiles divided by completed projectiles. Measures wasted shots after their outcomes are known.',
            near_miss_rate:'Projectiles that pass within two Unity units of an enemy without hitting, divided by completed projectiles. Helps distinguish narrow misses from poor aiming.',
            mean_shot_distance:'Average distance to the best-aligned live enemy at launch, in Unity units, across shots with a measured target. Shows the range at which the policy chooses to fire.',
            mean_first_fire_distance:'Average distance at the first measured shot of each episode, in Unity units. Shows the range at which the policy initiates fire.',
            mean_first_hit_distance:'Average distance at the first measured enemy hit of each episode, in Unity units. Shows the range at which the policy first deals damage.',
            mean_aim_error_deg:'Sum of requested aiming errors divided by aim samples, in degrees. Lower values mean requested aim is closer to a live enemy.',
            aim_within_5_rate:'Aim samples within five degrees of a live enemy divided by all aim samples. Measures how often the requested aim is closely aligned with a target.',
            turret_alignment_rate:'Aligned launches divided by sampled launches, using a five-degree tolerance between requested and actual launch direction. Separates turret alignment from target selection.',
            shots:'Number of shots fired in the observation interval. Use to judge firing volume and the sample size for hit statistics.',
            hits:'Number of unique damaging root projectiles in episodes with valid hit accounting in the interval. Counts successful projectiles, not individual damage events.',
            completed_shots:'Number of projectiles with resolved outcomes in the interval. Denominator for miss rate; excludes projectiles whose outcome is not yet known.',
            missed_shots:'Number of completed projectiles that missed in the interval. Compare with completed shots to assess wasted fire.',
            near_misses:'Number of projectiles that passed within two Unity units of an enemy without hitting in the interval. Indicates narrowly missed opportunities.',
            aim_samples:'Number of valid aiming observations in the interval. Indicates the sample size behind mean aiming error.',
        };
        if(Object.hasOwn(definitions,faction[2]))
            return side+' training: '+definitions[faction[2]];
    }
    const benchmark=/^evaluation_(score|timeout)_rate_(?:([1-6])p|map(32|64|128|256)|(pursuit|strafe))$/.exec(name);
    if(benchmark) {
        const subset=benchmark[2]?benchmark[2]+'-player scenarios':
            benchmark[3]?'map size '+benchmark[3]+' scenarios':
                'scenarios against the '+benchmark[4]+' opponent';
        return 'Final benchmark, '+subset+': '+(benchmark[1]==='score'
            ?'wins plus half of non-timeout draws divided by all matches; losses and timeouts score zero. Use to identify scenario-specific strengths.'
            :'timeouts divided by all matches. Use to identify scenarios where fights remain unresolved.');
    }
    if(/^eval_[a-z][a-z0-9_]{0,11}_[a-f0-9]{12}_(?:[a-f0-9]{8}|unverifi)$/.test(name)||
        /^eval_[a-z][a-z0-9_]{0,20}_[a-f0-9]{12}$/.test(name))
        return 'Independent fixed-suite success rate measured at an identified checkpoint. Compare only the same frozen suite definition and evaluator runtime.';
    if(name.startsWith('eval_')) {
        const meanings={
            win_count:'Number of controlled evaluation games won by the candidate.',
            loss_count:'Number of controlled evaluation games lost by the candidate.',
            draw_count:'Number of controlled evaluation games ending in a draw.',
            timeout_count:'Number of controlled evaluation matches reaching the time or step limit without a decisive result.',
            timeout_rate:'Timed-out evaluation matches divided by all evaluated matches. Reveals difficulty resolving fights.',
            match_count:'Number of matches in the independent checkpoint evaluation. Indicates sample size behind outcome rates.',
            score_rate:'Draw-adjusted controlled evaluation score: (wins + 0.5 × draws) divided by all evaluated games.',
            survival_rate:'Fraction of frozen Courier evaluation trials in which the candidate survives.',
            mean_lifespan:'Mean lifespan across independent Courier evaluation trials, measured in simulation steps.',
            mean_survival_score:'Mean project-defined survival score on the frozen Courier evaluation scenarios, not a survival rate.',
            mean_deliveries:'Mean deliveries per independent Courier evaluation trial.',
            total_deliveries:'Total deliveries in the independent Courier evaluation trials.',
            pickup_rate:'Fraction of eligible pickups completed in frozen Courier evaluation scenarios.',
            mean_steps_per_delivery:'Mean simulation steps per delivery in independent Courier evaluation trials.',
            gross_energy_per_step:'Mean gross energy expenditure per simulation step during Courier evaluation.',
            mean_reward:'Mean environment reward during the fixed Courier evaluation, not a substitute for independent survival.',
            mean_feedings:'Mean feeding events per independent Courier evaluation trial.',
            mean_births:'Mean births per independent Courier evaluation trial.',
        };
        for(const [suffix,description] of Object.entries(meanings))
            if(name.endsWith('_'+suffix))return description;
        return 'Project-reported independent evaluation measurement at a verified checkpoint. Compare only matching frozen suites and units.';
    }
    if(Object.hasOwn(HUB_METRIC_DESCRIPTIONS,name))return HUB_METRIC_DESCRIPTIONS[name];
    if(/^training_map_[a-z0-9_]{1,48}$/.test(name))
        return 'Completed learner matches on '+name.slice('training_map_'.length)
            .replaceAll('_','-')+' in this PPO update. Missing samples are not measured zeros.';
    const gpu=/^host_gpu_(\d+)_(busy_pct|used_vram_mb|temperature_c|hotspot_temperature_c|power_w)$/.exec(name);
    if(gpu)return 'Physical GPU '+gpu[1]+': '+HUB_GPU_METRIC_SUFFIXES[gpu[2]];
    const collector=/^collector_(\d+)_(.+)$/.exec(name);
    if(collector&&Object.hasOwn(HUB_COLLECTOR_METRIC_SUFFIXES,collector[2]))
        return 'Rollout collector '+collector[1]+': '+
            HUB_COLLECTOR_METRIC_SUFFIXES[collector[2]];
    const local=/^local_engine_(\d+)_(.+)$/.exec(name);
    if(local&&Object.hasOwn(HUB_LOCAL_ENGINE_METRIC_SUFFIXES,local[2]))
        return 'Local engine '+local[1]+': '+
            HUB_LOCAL_ENGINE_METRIC_SUFFIXES[local[2]];
    const display=name.replace(/_/g,' ');
    const unit=units.length?' (units: '+units.join('/')+')':'';
    return 'Uncatalogued '+display+unit+
        '. No definition is published for this metric; verify its meaning before comparing runs.';
}

function hubMetricValue(point,key) {
    return point.metrics?.[key.slice(7)]?.value;
}
// Instantaneous trainer rates are sampled at uneven intervals and the chart
// archive decimates older history. Use the actual retained counter and clock
// endpoints for throughput overlays, including zero-step intervals.
function hubThroughputWeights(points) {
    const weights=new Map();
    let previous=null;
    for(const point of points) {
        if(point.break_before)previous=null;
        if(point.evaluation_identity)continue;
        const step=point.steps_completed;
        const at=Date.parse(point.source_modified_at);
        if(!Number.isSafeInteger(step)||step<0||!Number.isFinite(at)) {
            previous=null;
            continue;
        }
        if(previous&&point.segment_id===previous.segment&&
            step>=previous.step&&at>previous.at)
            weights.set(point,{numerator:step-previous.step,denominator:(at-previous.at)/1000});
        previous={step,at,segment:point.segment_id};
    }
    return weights;
}
// Focus a short new run without changing any recorded step coordinates.
function hubComparisonRecentRange(runs, usable, mode) {
    if(mode==='full')return null;
    let earliest=Infinity,latest=-Infinity,newest=null;
    for(const run of runs) {
        if(run.job.evaluation_history_only)continue;
        let first=Infinity,last=-Infinity;
        for(const point of run.valid) {
            if(!usable(point)||point.evaluation_identity)continue;
            const step=point.steps_completed;
            if(!Number.isSafeInteger(step)||step<0)continue;
            first=Math.min(first,step);last=Math.max(last,step);
        }
        if(!Number.isFinite(first))continue;
        earliest=Math.min(earliest,first);latest=Math.max(latest,last);
        const created=Date.parse(run.job.created_at);
        if(!newest||created>newest.created||created===newest.created&&last>newest.last)
            newest={first,last,created};
    }
    if(!newest||!Number.isFinite(earliest)||newest.last!==latest)return null;
    const span=newest.last-newest.first,full=latest-earliest;
    if(!(span>0)||!(full>span))return null;
    if(mode==='auto'&&span>=full*0.02)return null;
    return {min:Math.max(earliest,newest.first-span),max:latest};
}
// A chart axis is either the recorded project step counter or an explicit,
// correctly unit-tagged trainer measurement. Never infer elapsed training
// time from asynchronous Hub heartbeat arrival or host utilization.
function hubComparisonAxisValue(point,key) {
    if(key==='steps_completed')
        return Number.isSafeInteger(point.steps_completed)&&point.steps_completed>=0
            ?point.steps_completed:null;
    if(key==='elapsed_training_seconds'||key==='active_training_time') {
        const metric=point.metrics?.[key];
        return metric?.unit==='seconds'&&Number.isFinite(metric.value)&&
            metric.value>=0?metric.value:null;
    }
    return null;
}

// Observational scaling evidence only. Chart histories are bounded/decimated;
// never use these summaries to tune a running job, select a winning model or
// claim experimental equivalence. An allocation is not a measured CPU/GPU use.
function hubScalingEvidence(runs,key,allJobs=[],leases=[]) {
    const name=typeof key==='string'&&key.startsWith('metric:')?key.slice(7):null;
    if(!name)return [];
    const median=values=>{
        const sorted=values.slice().sort((a,b)=>a-b);
        const middle=Math.floor(sorted.length/2);
        return sorted.length%2?sorted[middle]:
            (sorted[middle-1]+sorted[middle])/2;
    };
    // The learner's reservation is only one member of an atomic distributed
    // group. Read the separately reserved remote jobs; never infer resources
    // from collector counts, measured rates or machine CPU capacity.
    const allocation=job=>{
        const courierGroup=job.project_id==='courier'&&
            job.distributed_courier_managed===true;
        const distributed=job.distributed_rollout_managed===true||courierGroup;
        const workers=distributed?allJobs.filter(other=>
            other.project_id===(courierGroup?'courier_lineage':'tinybrains_rollout')&&
            other.frozen_parameters?.learner_job_id===job.id):[];
        if(distributed&&(workers.length<1||workers.length>(courierGroup?16:8)))return null;
        const pinnedThreads=distributed&&!courierGroup&&workers.every(worker=>
            Number.isSafeInteger(worker.frozen_parameters?.threads)&&
            worker.frozen_parameters.threads>=1&&
            Number.isSafeInteger(worker.resources?.cpus)&&
            worker.frozen_parameters.threads<=worker.resources.cpus)
            ?{
                threads:workers.reduce((sum,worker)=>
                    sum+worker.frozen_parameters.threads,0),
                cpus:workers.reduce((sum,worker)=>
                    sum+worker.resources.cpus,0),
            }:null;
        const members=[job,...workers].map((member,index)=>{
            const gpuCount=member.resources?.gpu_count;
            const lease=leases.find(item=>item.id===member.lease_id&&
                item.job_id===member.id&&
                item.project_id===member.project_id&&
                item.machine_id===member.assigned_machine_id&&
                item.issued_by==='experiment-hub'&&
                ['acknowledged','released'].includes(item.status)&&
                item.resources?.cpus===member.resources?.cpus&&
                item.resources?.ram_mb===member.resources?.ram_mb&&
                item.resources?.gpu_count===gpuCount&&
                (item.resources?.gpu_mode||'exclusive')===
                    (member.resources?.gpu_mode||'exclusive')&&
                (item.resources?.gpu_vram_mb??0)===(member.resources?.gpu_vram_mb??0)&&
                (item.resources?.gpu_compute_pct??100)===(member.resources?.gpu_compute_pct??100)&&
                (item.resources?.min_gpu_vram_mb??0)===(member.resources?.min_gpu_vram_mb??0));
            const pinned=lease?.gpu_bindings;
            // A CPU-only job still requires its own genuine frozen lease.
            // Otherwise project metadata could be mistaken for a proven
            // physical allocation when drawing marginal CPU comparisons.
            const physical=lease&&Number.isSafeInteger(gpuCount)&&gpuCount===0
                ?[]:Array.isArray(pinned)&&pinned.length===gpuCount&&
                    pinned.every(item=>/^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/.test(
                        item.pci_address||''))
                    ?pinned.map(item=>item.pci_address).sort():null;
            return {
                host:member.assigned_machine_id,
                role:index===0?'learner':'collector',
                shared_policy:member.frozen_parameters?.shared_policy===true,
                cpus:member.resources?.cpus,
                ram_mb:member.resources?.ram_mb,
                gpus:gpuCount,
                mode:member.resources?.gpu_mode||'exclusive',
                gpu_vram_mb:member.resources?.gpu_vram_mb??0,
                gpu_compute_pct:member.resources?.gpu_compute_pct??100,
                min_gpu_vram_mb:member.resources?.min_gpu_vram_mb??0,
                gpu_ids:physical,
            };
        });
        if(members.some(member=>!member.host||
            !Number.isSafeInteger(member.cpus)||member.cpus<1||
            !Number.isSafeInteger(member.ram_mb)||member.ram_mb<1||
            !Number.isSafeInteger(member.gpus)||member.gpus<0))
            return null;
        // The learner and its slot-pinned shared-policy collectors may
        // share a host, but only with separate acknowledged exclusive
        // GPU leases. Other distributed members require distinct hosts.
        const ownersByHost=new Map();
        for(const member of members) {
            if(!ownersByHost.has(member.host))ownersByHost.set(member.host,[]);
            ownersByHost.get(member.host).push(member);
        }
        if([...ownersByHost].some(([host,owners])=>owners.length>1&&
            (!courierGroup||job.frozen_parameters?.shared_policy!==true||
                owners.filter(owner=>owner.role==='learner').length!==
                    (host===job.assigned_machine_id?1:0)||
                owners.some(owner=>owner.shared_policy!==true||
                    owner.mode!=='exclusive'||owner.gpus!==1||
                    owner.gpu_ids?.length!==1)||
                new Set(owners.map(owner=>owner.gpu_ids[0])).size!==owners.length)))
            return null;
        members.sort((a,b)=>a.host.localeCompare(b.host)||
            a.role.localeCompare(b.role)||
            (a.gpu_ids?.[0]||'').localeCompare(b.gpu_ids?.[0]||''));
        return {
            members,
            cpus:members.reduce((total,m)=>total+m.cpus,0),
            gpus:members.reduce((total,m)=>total+m.gpus,0),
            host:members.map(m=>m.host).join(' + '),
            topology:members.map(m=>m.host+':'+m.role).join('|'),
            gpu_mode:members.map(m=>m.mode).join('|'),
            claims_verified:members.every(m=>m.gpu_ids!==null),
            collector_threads:pinnedThreads?.threads??null,
            collector_cpus:courierGroup
                ?workers.reduce((sum,worker)=>sum+worker.resources.cpus,0)
                :pinnedThreads?.cpus??null,
        };
    };
    const rows=runs.map(run=>{
        const points=hubComparisonPoints(run);
        let lastBreak=0;
        for(let i=1;i<points.length;i++)
            if(points[i].break_before)lastBreak=i;
        const recent=points.slice(lastBreak);
        const observations=recent.map(point=>point.metrics?.[name])
            .filter(m=>m?.unit==='rate'&&
                Number.isFinite(m.value)&&m.value>=0)
            .map(m=>m.value);
        const resources=allocation(run.job);
        return {
            slot:run.slot,job_id:run.job.id,
            configuration_sha256:run.job.configuration_sha256,
            host:resources?.host||null,
            topology:resources?.topology||null,
            claims_verified:resources?.claims_verified===true,
            collector_threads:resources?.collector_threads??null,
            collector_cpus:resources?.collector_cpus??null,
            members:resources?.members||null,
            lineage:run.job.artifact_lineage_root_id||run.job.id,
            status:run.job.status,
            distributed:run.job.distributed_rollout_managed===true||
                run.job.project_id==='courier'&&
                run.job.distributed_courier_managed===true,
            cpus:resources?.cpus??null,
            gpus:resources?.gpus??null,
            gpu_mode:resources?.gpu_mode||null,
            sample_count:observations.length,
            median_rate:observations.length?median(observations):null,
            low_rate:observations.length?Math.min(...observations):null,
            high_rate:observations.length?Math.max(...observations):null,
            comparison:null,
        };
    });
    const samePerHost=(a,b,key)=>a.members.every((m,i)=>
        m[key]===b.members[i][key]);
    const samePhysicalGpus=(a,b)=>a.members.every((m,i)=>
        m.gpu_ids.length===b.members[i].gpu_ids.length&&
        m.gpu_ids.every((id,j)=>id===b.members[i].gpu_ids[j]));
    const retainsPhysicalGpus=(a,b)=>a.members.every((m,i)=>
        b.members[i].gpu_ids.every(id=>m.gpu_ids.includes(id)));
    const nondecreasing=(a,b,key)=>a.members.every((m,i)=>
        m[key]>=b.members[i][key]);
    for(const row of rows) {
        if(!row.members||!row.claims_verified||row.sample_count<5||
            !['finished','stopped','completed','ended_early'].includes(row.status)||
            !/^[0-9a-f]{64}$/.test(row.configuration_sha256||''))continue;
        const comparable=rows.filter(other=>other!==row&&
            other.members&&other.claims_verified&&other.sample_count>=5&&
            other.distributed===row.distributed&&
            ['finished','stopped','completed','ended_early'].includes(other.status)&&
            other.topology===row.topology&&
            other.configuration_sha256===row.configuration_sha256&&
            other.gpu_mode===row.gpu_mode&&
            ['ram_mb','gpu_vram_mb','gpu_compute_pct',
                'min_gpu_vram_mb'].every(key=>samePerHost(row,other,key))&&
            other.median_rate!==null);
        // A group is comparable only if all member hosts and GPU modes
        // match. No machine may lose CPU capacity in an "added CPU" trial,
        // or silently exchange GPU/CPU allocation with another member.
        const cpuBase=comparable.filter(other=>
            other.gpus===row.gpus&&samePerHost(row,other,'gpus')&&
            samePhysicalGpus(row,other)&&
            other.cpus<row.cpus&&nondecreasing(row,other,'cpus'))
            .sort((a,b)=>b.cpus-a.cpus)[0];
        const gpuBase=comparable.filter(other=>
            other.cpus===row.cpus&&samePerHost(row,other,'cpus')&&
            retainsPhysicalGpus(row,other)&&
            other.gpus<row.gpus&&nondecreasing(row,other,'gpus'))
            .sort((a,b)=>b.gpus-a.gpus)[0];
        const baseline=cpuBase||gpuBase;
        if(baseline) {
            const resource=cpuBase?'cpu':'gpu';
            const delta=row[resource+'s']-baseline[resource+'s'];
            row.comparison={
                resource,baseline_slot:baseline.slot,delta_resources:delta,
                median_delta:row.median_rate-baseline.median_rate,
                marginal_rate:(row.median_rate-baseline.median_rate)/delta,
                shared_lineage:row.lineage===baseline.lineage,
            };
        }
    }
    return rows;
}
// Generic, observational profile of recorded duration measurements.
// Units of seconds or milliseconds do not prove a per-update stage duration:
// cumulative clocks and overlapping work must not be added or compared as
// exclusive CPU/GPU time.
function hubMeasuredSeconds(run) {
    const points=hubComparisonPoints(run);
    let lastBreak=0;
    for(let i=1;i<points.length;i++)
        if(points[i].break_before)lastBreak=i;
    const recent=points.slice(lastBreak).slice(-64);
    const values=new Map();
    for(const point of recent)
        for(const [key,item] of Object.entries(point.metrics||{})) {
            // This explicitly cumulative run clock is already an X-axis
            // choice; ranking its median among phases hides useful timings.
            if(key==='elapsed_training_seconds'||key==='active_training_time'||
                key==='job_cpu_throttled_seconds')continue;
            const scale=item?.unit==='seconds'?1:
                item?.unit==='milliseconds'?0.001:null;
            if(scale===null||!Number.isFinite(item.value)||
                item.value<0||item.value>1e12)continue;
            if(!values.has(key))values.set(key,[]);
            values.get(key).push(item.value*scale);
        }
    const rows=[];
    for(const [key,samples] of values) {
        if(samples.length<5)continue;
        const sorted=samples.slice().sort((a,b)=>a-b);
        const mid=Math.floor(sorted.length/2);
        const median=sorted.length%2?sorted[mid]:
            (sorted[mid-1]+sorted[mid])/2;
        rows.push({key,samples:samples.length,median,
            minimum:sorted[0],maximum:sorted.at(-1)});
    }
    return rows.sort((a,b)=>b.median-a.median||
        a.key.localeCompare(b.key)).slice(0,12);
}
// Read-only, next-run guidance from actual paired per-update collector rates.
// Never modify a running job or infer unmeasured machine scaling.
function hubRolloutWeightRecommendation(run) {
    const job=run.job;
    if(job.project_id!=='tinybrains'||job.distributed_rollout_managed!==true||
        job.frozen_parameters?.remote_rollouts!==true||
        !['finished','stopped'].includes(job.status))return null;
    const points=hubComparisonPoints(run);
    let lastBreak=0;
    for(let i=1;i<points.length;i++)
        if(points[i].break_before)lastBreak=i;
    const recent=points.slice(lastBreak).slice(-64);
    let collectorCount=null;
    const complete=[];
    for(const point of recent) {
        const metrics=point.metrics||{};
        const count=metrics.collector_count;
        if(count?.unit!=='count'||!Number.isSafeInteger(count.value)||
            count.value<2||count.value>9)continue;
        if(collectorCount===null)collectorCount=count.value;
        if(count.value!==collectorCount)return null;
        const rates=[],targets=[];
        for(let i=0;i<collectorCount;i++) {
            const rate=metrics['collector_'+i+'_decisions_per_second'];
            const target=metrics['collector_'+i+'_action_target'];
            if(rate?.unit!=='rate'||!Number.isFinite(rate.value)||
                rate.value<=0||target?.unit!=='count'||
                !Number.isSafeInteger(target.value)||target.value<1)break;
            rates.push(rate.value);
            targets.push(target.value);
        }
        if(rates.length===collectorCount)complete.push({rates,targets});
    }
    if(complete.length<5)return null;
    // Shard work shares are frozen for this run. If the published targets
    // changed, these historical rate samples do not support one recommendation.
    const targets=complete[0].targets;
    if(complete.some(sample=>sample.targets.some((v,i)=>v!==targets[i])))
        return null;
    const original=job.frozen_parameters.rollout_action_weights;
    if(original!==undefined&&(!Array.isArray(original)||
        original.length!==collectorCount))return null;
    const latest=complete.slice(-32);
    const median=values=>{
        const sorted=values.slice().sort((a,b)=>a-b);
        const middle=Math.floor(sorted.length/2);
        return sorted.length%2?sorted[middle]:
            (sorted[middle-1]+sorted[middle])/2;
    };
    const rates=targets.map((_,i)=>median(latest.map(x=>x.rates[i])));
    const smallest=Math.min(...rates),largest=Math.max(...rates);
    if(!Number.isFinite(smallest)||smallest<=0||largest/smallest>1024)
        return null;
    // Approximate relative rates in small deterministic integer weights.
    // Bound every value to TinyBrains' frozen CLI range [1,1024].
    const scale=Math.min(16,1024/(largest/smallest));
    const raw=rates.map(rate=>Math.max(1,Math.round(rate/smallest*scale)));
    const gcd=(a,b)=>b?gcd(b,a%b):a;
    const divisor=raw.reduce(gcd);
    return {
        job_id:job.id,
        profile:job.frozen_parameters.profile,
        profile_sha256:job.frozen_parameters.profile_sha256,
        weights:raw.map(value=>value/divisor),
        current:original||Array(collectorCount).fill(1),
        rates,targets,samples:latest.length,
        // A new target can change throughput; this is a starting estimate.
    };
}

// Preserve the operator's explicit chart selection while adding balanced
// collector timing pairs.
// Full source telemetry remains in the separate observation archive.
function hubDistributedMetricSelection(selected,remoteCount) {
    if(!Array.isArray(selected)||!Number.isSafeInteger(remoteCount)||
        remoteCount<1||remoteCount>8)
        throw Error('Choose recorded metrics and 1–8 approved collectors.');
    const total=remoteCount+1;
    const required=['collector_count',...Array.from({length:total},(_,i)=>[
        'collector_'+i+'_decisions_per_second',
        'collector_'+i+'_action_target',
    ]).flat()];
    const names=[...new Set([...selected,...required])];
    const includePair=(first,second)=>{
        const missing=[first,second].filter(name=>!names.includes(name));
        names.push(...missing);
    };
    for(let i=0;i<total;i++) {
        includePair('collector_'+i+'_rollout_engine_step_seconds',
            'collector_'+i+'_learner_inference_seconds');
        includePair('collector_'+i+'_observation_prepare_seconds',
            'collector_'+i+'_opponent_processing_seconds');
    }
    for(let i=0;i<total;i++) {
        const model='collector_'+i+'_model_prepare_seconds';
        if(!names.includes(model))names.push(model);
        const matchRate='collector_'+i+'_match_steps_per_second';
        if(!names.includes(matchRate))names.push(matchRate);
        if(i>0) {
            const roundtrip='collector_'+i+'_roundtrip_seconds';
            if(!names.includes(roundtrip))names.push(roundtrip);
        }
    }
    return names;
}
function hubCollectorStageProfile(run) {
    const job=run.job;
    if(job.project_id!=='tinybrains'||job.distributed_rollout_managed!==true||
        job.frozen_parameters?.remote_rollouts!==true)return null;
    const points=hubComparisonPoints(run);
    let lastBreak=0;
    for(let i=1;i<points.length;i++)
        if(points[i].break_before)lastBreak=i;
    const recent=points.slice(lastBreak).slice(-64);
    let count=null;
    for(const point of recent) {
        const item=point.metrics?.collector_count;
        if(item?.unit!=='count'||!Number.isSafeInteger(item.value)||
            item.value<2||item.value>9)continue;
        if(count!==null&&count!==item.value)return null;
        count=item.value;
    }
    if(count===null)return null;
    const value=(metrics,slot,name,unit)=>{
        const item=metrics['collector_'+slot+'_'+name];
        return item?.unit===unit&&Number.isFinite(item.value)&&
            item.value>=0?item.value:null;
    };
    const median=values=>{
        if(!values.length)return null;
        const sorted=values.slice().sort((a,b)=>a-b);
        const middle=Math.floor(sorted.length/2);
        return sorted.length%2?sorted[middle]:
            (sorted[middle-1]+sorted[middle])/2;
    };
    const slots=[];
    for(let slot=0;slot<count;slot++) {
        const samples=[];
        for(const point of recent) {
            const metrics=point.metrics||{};
            if(metrics.collector_count?.value!==count)continue;
            const engine=value(metrics,slot,'rollout_engine_step_seconds','seconds');
            const inference=value(metrics,slot,'learner_inference_seconds','seconds');
            const rate=value(metrics,slot,'decisions_per_second','rate');
            if(engine===null||inference===null||rate===null)continue;
            samples.push({
                engine,inference,rate,
                matchRate:value(metrics,slot,'match_steps_per_second','rate'),
                observation:value(metrics,slot,'observation_prepare_seconds','seconds'),
                opponent:value(metrics,slot,'opponent_processing_seconds','seconds'),
                model:value(metrics,slot,'model_prepare_seconds','seconds'),
                roundtrip:value(metrics,slot,'roundtrip_seconds','seconds'),
            });
        }
        if(samples.length<5)continue;
        const latest=samples.slice(-32);
        const observed=key=>{
            const values=latest.map(sample=>sample[key]);
            return values.every(v=>v!==null)?median(values):null;
        };
        slots.push({
            slot,samples:latest.length,
            engine:observed('engine'),inference:observed('inference'),
            observation:observed('observation'),opponent:observed('opponent'),
            rate:observed('rate'),matchRate:observed('matchRate'),
            model:observed('model'),
            roundtrip:observed('roundtrip'),
        });
    }
    return slots.length?{job_id:job.id,collector_count:count,slots}:null;
}
function trialBatchLabel(job) {
    const batch=job.trial_batch;
    return batch?' · batch '+batch.id.slice(-8)+' · trial '+batch.index+'/'+batch.size:'';
}
function hubCsvCell(value) {
    if(value==null)return '';
    let str=String(value);
    // Prevent user-supplied labels from becoming spreadsheet formulas.
    if(typeof value==='string'&&str.trimStart().length&&
        '=+-@'.includes(str.trimStart()[0]))str="'"+str;
    return /[,\r\n"]/.test(str)?'"'+str.replaceAll('"','""')+'"':str;
}
function hubComparisonCsv(exported) {
    const fields=[
        'slot','job_id','project_id','configuration_name','run_name','configuration_sha256',
        'selected_x_axis','selected_metric','selected_metrics','assigned_machine_id',
        'artifact_lineage_root_id','continuation_of_job_id','continuation_mode',
        'environment_overrides_json','training_stage','status',
        'observed_at','source_modified_at','experiment_id','segment_id',
        'break_before','steps_completed','x_value',
        'trial_batch_id','trial_batch_index','trial_batch_size',
        'resource_bundle_id','resource_bundle_index','resource_bundle_size',
        'evaluation_suite_id','evaluation_suite_sha256',
        'evaluation_runtime_sha256','evaluation_checkpoint_sha256',
        'evaluation_dispatch_id','evaluation_timestamp',
        'evaluation_trials','evaluation_successes',
        'evaluation_status','evaluation_source_kind',
        'evaluation_source_checkpoint_name','evaluation_source_report_sha256',
        'evaluation_archive_total_records','evaluation_export_is_sampled',
    ];
    const metrics=new Set(exported.metrics||[]);
    const weighted=new Set(exported.runs.flatMap(run=>run.points.flatMap(point=>Object.keys(point.metric_weights||{}))));
    for(const key of [...metrics].sort()) {
        fields.push('metric_'+key,'unit_'+key);
        if(weighted.has(key))fields.push('numerator_'+key,'denominator_'+key);
    }
    const rows=exported.runs.flatMap(run=>run.points.map(point=>({
        slot:run.slot,job_id:run.job_id,project_id:exported.project_id,
        configuration_name:run.configuration_name,
        run_name:run.run_name||'',
        configuration_sha256:run.configuration_sha256,
        selected_x_axis:exported.x_axis,
        selected_metric:exported.metric,
        selected_metrics:(exported.metrics||[]).join('|'),
        assigned_machine_id:run.assigned_machine_id,
        artifact_lineage_root_id:run.artifact_lineage_root_id,
        continuation_of_job_id:run.continuation_of_job_id,
        continuation_mode:run.continuation_mode,
        environment_overrides_json:JSON.stringify(run.environment_overrides||{}),
        training_stage:run.training_stage,
        trial_batch_id:run.trial_batch?.id,
        trial_batch_index:run.trial_batch?.index,
        trial_batch_size:run.trial_batch?.size,
        resource_bundle_id:run.resource_bundle?.id,
        resource_bundle_index:run.resource_bundle?.index,
        resource_bundle_size:run.resource_bundle?.size,
        status:run.status,...point,
        evaluation_suite_id:point.evaluation_identity?.suite_id,
        evaluation_suite_sha256:point.evaluation_identity?.suite_sha256,
        evaluation_runtime_sha256:point.evaluation_identity?.runtime_sha256,
        evaluation_checkpoint_sha256:point.evaluation_identity?.checkpoint_sha256,
        evaluation_dispatch_id:point.evaluation_identity?.dispatch_id,
        evaluation_timestamp:point.evaluation_identity?.evaluated_at,
        evaluation_trials:point.evaluation_identity?.trials,
        evaluation_successes:point.evaluation_identity?.successes,
        evaluation_status:point.evaluation_identity?.comparison_status,
        evaluation_source_kind:point.evaluation_identity?.source_kind,
        evaluation_source_checkpoint_name:
            point.evaluation_identity?.source_checkpoint_name,
        evaluation_source_report_sha256:
            point.evaluation_identity?.source_report_sha256,
        evaluation_archive_total_records:run.evaluation_history_total_records,
        evaluation_export_is_sampled:run.evaluation_history_export_is_sampled,
        ...Object.fromEntries(Object.entries(point.metrics||{}).flatMap(
            ([key,metric])=>[
                ['metric_'+key,metric.value],
                ['unit_'+key,metric.unit],
                ...(point.metric_weights?.[key]?[['numerator_'+key,point.metric_weights[key].numerator],
                    ['denominator_'+key,point.metric_weights[key].denominator]]:[]),
            ])),
    })));
    const crlf=String.fromCharCode(13,10);
    return String.fromCharCode(0xFEFF)+fields.join(',')+crlf+
        rows.map(row=>fields.map(f=>hubCsvCell(row[f])).join(','))
            .join(crlf)+crlf;
}

// A read-only cross-project view. No dependency record is ever mutated
// by rendering, and observed native completion is not benchmark success.
function sequenceRowsForJobs(jobs) {
    const successor=new Map();
    for(const job of jobs) {
        const parent=job.after_job_id||job.continuation_of_job_id;
        if(!parent||job.status==='cancelled')continue;
        if(!successor.has(parent))successor.set(parent,[]);
        successor.get(parent).push(job);
    }
    return jobs.filter(job=>!job.after_job_id&&!job.continuation_of_job_id&&
        successor.has(job.id))
        .sort((a,b)=>String(b.created_at||'').localeCompare(
            String(a.created_at||'')))
        .slice(0,20).map(root=>{
            const chain=[root],visited=new Set([root.id]);
            let conflict=false,forkCount=0;
            while(true) {
                const owner=chain[chain.length-1];
                const candidates=successor.get(owner.id)||[];
                if(candidates.length>1) {
                    if(owner.status==='finished'&&owner.capacity_released_at&&
                        owner.checkpoint_ready_verified===true&&
                        /^[a-f0-9]{64}$/.test(String(owner.checkpoint_model_sha256||''))&&
                        candidates.every(j=>j.continuation_of_job_id===owner.id)) {
                        forkCount=candidates.length;
                    }else conflict=true;
                    break;
                }
                const child=candidates[0];
                if(!child)break;
                if(visited.has(child.id)){conflict=true;break;}
                visited.add(child.id);
                chain.push(child);
            }
            // A finished or evaluation-stopped stage is only complete
            // when it can actually hand off its queued successor. Read
            // coordinator-owned decisions; never infer evaluation or
            // checkpoint authority from a terminal state in the browser.
            const completed=(job,index)=>Boolean(job.capacity_released_at&&
                job.independent_sequence_complete===true&&
                (chain[index+1]?.continuation_of_job_id!==job.id||
                    job.checkpoint_continuation_complete===true));
            const current=chain.find((job,index)=>!completed(job,index))||
                chain[chain.length-1];
            const blocked=chain.find(job=>job.status==='waiting_predecessor');
            return {root,chain,current,canCancel:!conflict&&!forkCount,
                completed:chain.filter(completed).length,
                reason:conflict?'Conflicting or cyclic successor records; inspect the registry.'
                    :forkCount?'Verified checkpoint has '+forkCount+
                        ' independent continuation branches. Manage queued jobs individually.'
                    :blocked?.predecessor_wait?.reason||
                        current?.status_reason||'—'};
        });
}

// Older live services and unreleased claims remain operable even when
// the registry contains far more historical jobs than a table can show.
function hubVisibleJobs(jobs,limit) {
    const priority=job=>{
        if(['running','start_requested','launch_requested','stop_requested']
            .includes(job.status))return 4;
        if(!job.capacity_released_at&&
            ['failed','unverified'].includes(job.status))return 3;
        if(!job.capacity_released_at&&job.lease_id&&(
            ['finished','stopped','waiting_adapter'].includes(job.status)))
            return 2;
        if(job.status==='waiting_predecessor'&&
            ['needs_review','broken_lineage'].includes(job.predecessor_wait?.status))
            return 3;
        return 0;
    };
    const ordered=jobs.map((job,index)=>({job,index,priority:priority(job)}))
        .sort((a,b)=>b.priority-a.priority||b.index-a.index);
    // Do not discard live or capacity-holding jobs just because a machine
    // has accumulated more records than the historical display limit.
    const actionable=ordered.filter(item=>item.priority>=2).length;
    return ordered.slice(0,Math.max(limit,actionable)).map(item=>item.job);
}

function approvedTinyBrainsProfiles(machines) {
    const profiles=new Map();
    for(const machine of machines) {
        if(machine.status!=='connected'||!['win32','linux'].includes(machine.agent_platform))continue;
        for(const [profile,digest] of Object.entries(machine.tinybrains_profiles||{})) {
            const key=profile+':'+digest;
            if(!profiles.has(key))
                profiles.set(key,{profile,digest,workers:0,cudaWorkers:0});
            profiles.get(key).workers++;
            if(machine.tinybrains_cuda_profiles?.includes(profile))
                profiles.get(key).cudaWorkers++;
        }
    }
    return [...profiles.entries()].sort(([a],[b])=>a.localeCompare(b));
}

// Version polling is intentionally independent of the local service controls
// and the larger Hub UI initializer. A missing service panel or a later UI
// exception must not leave the running version stuck at "checking".
(function observeHubVersion() {
    const status=document.getElementById('hub-version-status');
    if(!status)return; // The production Bees page has no standalone version.
    const generation=status.dataset.generation||null;
    const commit=status.dataset.commit||null;
    const frontendRevision=status.dataset.frontendRevision||null;
    const initial=status.textContent;
    const showUpdate=(level,reason)=>{
        status.dataset.updateLevel=level;
        status.dataset.updateReason=reason;
        status.prepend(hubReadinessMark(level,level==='green'?'Current':level==='yellow'?'Update pending':'Update issue'),document.createTextNode(' · '));
    };
    // Never discard a local draft because a new coordinator/UI release appeared.
    // Surface the update and let the operator reload after saving their work.
    const reloadButton=document.createElement('button');
    reloadButton.type='button';
    reloadButton.textContent='Reload Hub';
    reloadButton.title='Reload the dashboard after saving any unfinished draft. Worker release activation is automatic and independent of this reload.';
    reloadButton.addEventListener('click',()=>window.location.reload());
    const versionControls=document.createElement('div');
    versionControls.className='hub-version-controls';
    status.replaceWith(versionControls);
    versionControls.append(status,reloadButton);
    const desktopControls=document.createElement('div');
    desktopControls.className='hub-desktop-controls';
    desktopControls.hidden=true;
    const desktopMessage=document.createElement('small');
    desktopMessage.setAttribute('role','status');
    const desktopButtons=[];
    const networkControls=document.createElement('div');
    networkControls.className='hub-observe-networks';
    networkControls.hidden=true;
    const checkpointSelect=document.createElement('select');
    const opponentSelect=document.createElement('select');
    const selections=[checkpointSelect,opponentSelect];
    for(const [index,select] of selections.entries()) {
        select.setAttribute('aria-label','Observe network '+(index+1));
        select.title=index===0?'Network 1 determines the curriculum environment.':
            'Network 2 is the opposing policy in the same environment.';
        select.append(new Option('Network '+(index+1)+' · Latest network',''));
        networkControls.append(select);
    }
    opponentSelect.prepend(new Option('Network 2 · Same as network 1','same'));
    opponentSelect.value='same';
    opponentSelect.hidden=true;
    const actionModeSelect=document.createElement('select');
    actionModeSelect.setAttribute('aria-label','Observe action mode');
    actionModeSelect.title='Stochastic samples policy actions as live training does; deterministic uses evaluation actions.';
    actionModeSelect.append(new Option('Stochastic actions','stochastic'),
        new Option('Deterministic actions','deterministic'));
    networkControls.append(actionModeSelect);
    let checkpoints=new Map(),checkpointCheckedAt=0,checkpointLoading=false,desktopBusy=false;
    // A continuation copies identical boundary records into its own archive.
    // Keep the selected model stable while updating the owning job ID.
    const checkpointKey=row=>[row.completed_stage,row.step,row.model_sha256].join(':');
    async function refreshObserveCheckpoints() {
        if(checkpointLoading||Date.now()-checkpointCheckedAt<30000)return;
        checkpointLoading=true;
        checkpointCheckedAt=Date.now();
        try {
            const response=await fetch('/api/hub/desktop/observe-checkpoints',{cache:'no-store'});
            const data=await response.json();
            if(!response.ok)throw Error(data.error||'HTTP '+response.status);
            if(!Array.isArray(data.checkpoints))throw Error('Invalid checkpoint list.');
            checkpoints=new Map(data.checkpoints.map(row=>[checkpointKey(row),row]));
            for(const [index,select] of selections.entries()) {
                const previous=select.value;
                const prefix='Network '+(index+1)+' · ';
                const options=[new Option(prefix+'Latest network','')];
                if(index===1)options.unshift(new Option(prefix+'Same as network 1','same'));
                for(const [key,row] of [...checkpoints].reverse())
                    options.push(new Option(prefix+(row.completed_stage===null?'Periodic checkpoint':'Stage '+row.completed_stage)+' · '+row.step.toLocaleString()+' steps',key));
                if(previous&&previous!=='same'&&!checkpoints.has(previous))
                    options.push(new Option(prefix+'Selected checkpoint no longer available',previous));
                select.replaceChildren(...options);
                select.value=previous;
                select.title=index===0?'Network 1 determines the curriculum environment.':
                    'Network 2 is the opposing policy in the same environment.';
            }
            if(!desktopBusy&&desktopMessage.textContent.startsWith('Checkpoint list unavailable:'))
                desktopMessage.textContent='';
        }catch(error){
            for(const select of selections)
                select.title='Checkpoint list unavailable: '+String(error.message||error);
            if(!checkpoints.size&&!desktopBusy)desktopMessage.textContent=checkpointSelect.title;
        }finally{
            checkpointLoading=false;
        }
    }
    function desktopButton(label,operation,description,confirmation=null) {
        const button=document.createElement('button');
        button.type='button';
        button.textContent=label;
        button.title=description;
        button.addEventListener('click',async()=>{
            if(confirmation&&!window.confirm(confirmation))return;
            if(desktopBusy)return;
            const body={confirm_action:true};
            if(operation==='observe') {
                const selected=checkpointSelect.value;
                const opponent=opponentSelect.hidden?'same':opponentSelect.value;
                const checkpoint=selected?checkpoints.get(selected):null;
                const opponentCheckpoint=opponent&&opponent!=='same'?checkpoints.get(opponent):null;
                if((selected&&!checkpoint)||(opponent&&opponent!=='same'&&!opponentCheckpoint)) {
                    desktopMessage.textContent='Selected checkpoint is unavailable. Choose another checkpoint.';
                    return;
                }
                body.action_mode=actionModeSelect.value;
                if(checkpoint)body.checkpoint=checkpoint;
                if(opponent!=='same')body.opponent_checkpoint=opponentCheckpoint;
            }
            desktopBusy=true;
            [...selections,actionModeSelect].forEach(select=>select.disabled=true);
            desktopButtons.forEach(item=>item.disabled=true);
            desktopMessage.textContent='Opening local terminal…';
            try {
                const response=await fetch('/api/hub/desktop/'+operation,{
                    method:'POST',headers:{'Content-Type':'application/json'},
                    body:JSON.stringify(body),
                });
                const data=await response.json();
                if(!response.ok||data.requested!==true)
                    throw Error(data.error||'Desktop operation was not accepted.');
                desktopMessage.textContent=data.message;
            }catch(error){
                desktopMessage.textContent=String(error.message||error);
            }finally{
                desktopBusy=false;
                [...selections,actionModeSelect].forEach(select=>select.disabled=false);
                desktopButtons.forEach(item=>item.disabled=false);
            }
        });
        desktopButtons.push(button);
        desktopControls.append(button);
    }
    desktopButton('Observe','observe',
        'Watch two selected networks compete in Unity. Latest requests the current learner model. Network 1 determines the environment; the teams alternate Bee/Human sides. CPU inference; no training experience is submitted.');
    desktopControls.append(networkControls);
    desktopButton('Pull and rebuild','rebuild',
        'Fetch the approved Bees source, build and install a Linux Unity worker release. The Hub adopts releases at its safe idle boundary.',
        'Pull and rebuild the Halifax Unity worker? Close the Bees Unity Editor first. Training will not be stopped; the new worker release will be selected for safe idle adoption.');
    desktopControls.append(desktopMessage);
    versionControls.after(desktopControls);
    let versionChecking=false;
    async function checkVersion() {
        if(versionChecking)return;
        versionChecking=true;
        try {
            const response=await fetch('/api/hub/software/version',{
                cache:'no-store',signal:AbortSignal.timeout(60000),
            });
            if(!response.ok)
                throw Error('HTTP '+response.status);
            const data=await response.json();
            if(!data||typeof data!=='object'||
                typeof data.generation!=='string'||!data.generation)
                throw Error('Invalid version response');
            desktopControls.hidden=data.bees_desktop_actions!==true;
            networkControls.hidden=data.bees_observe_checkpoints!==true;
            opponentSelect.hidden=data.bees_observe_network_pair!==true;
            if(!desktopControls.hidden&&!networkControls.hidden)void refreshObserveCheckpoints();
            if(data.generation!==generation||
                (data.source_commit||null)!==commit||
                (data.frontend_revision||null)!==frontendRevision) {
                status.textContent='A newer Hub version is active ('+
                    (data.source_commit?.slice(0,12)||'new release')+
                    '). Save any unfinished draft, then reload to use it.';
                showUpdate('yellow','Reload Hub to use the active frontend');
                return;
            }
            reloadButton.textContent='Reload Hub';
            const updated=data.updated_at&&Number.isFinite(Date.parse(data.updated_at))
                ?new Date(data.updated_at).toLocaleString():null;
            status.textContent='Hub '+(data.source_commit?.slice(0,12)||'version unknown')+
                (updated
                    ?data.timestamp_kind==='activated'
                        ?' · Last updated: '+updated
                        :' · Source committed: '+updated
                    :' · Update time unavailable')+
                (data.frontend_commit&&data.frontend_commit!==data.source_commit
                    ?' · UI '+data.frontend_commit.slice(0,12):'')+
                (data.activated_source_commit&&data.activated_source_commit!==data.source_commit
                    ?' · Active source '+data.activated_source_commit.slice(0,12):'')+
                (data.checkout_commit&&data.checkout_commit!==(data.activated_source_commit||data.source_commit)
                    ?' · Checkout '+data.checkout_commit.slice(0,12):'')+
                (data.pending_source_commit
                    ?' · Source update pending ('+data.pending_source_commit.slice(0,12)+')':'')+
                (data.release_error?' · Release check: '+data.release_error:'')+
                (data.pending_commit
                    ?' · Coordinator update waiting to activate ('+
                        data.pending_commit.slice(0,12)+')':'')+
                (data.pending_agent_commit
                    ?' · Agent update pending activation ('+
                        data.pending_agent_commit.slice(0,12)+')':'')+
                (data.activation_reason
                    ?' · '+data.activation_reason:'');
            if(data.release_error)showUpdate('red',data.release_error);
            else if(data.pending_source_commit||data.pending_commit||data.pending_agent_commit||data.activation_reason)
                showUpdate('yellow',data.activation_reason||'Hub source or agent activation pending');
            else if(!data.latest_source_commit||!data.activated_source_commit)
                showUpdate('yellow','Latest or active Hub source unverified');
            else showUpdate('green','Hub source current');
        }catch(error) {
            // Preserve the server-rendered running version, and surface the
            // failed check rather than hiding it behind a permanent spinner.
            status.textContent=initial+' · Update check unavailable: '+
                String(error.message||error);
            showUpdate('yellow','Hub source check unavailable');
        }finally{versionChecking=false;}
    }
    checkVersion();
    setInterval(checkVersion,10000);
})();

document.addEventListener('DOMContentLoaded', () => {
    const $ = id => document.getElementById(id);
    const syncEvaluationRateStep=bindDesignNumberStep($('hub-evaluation-rate'));
    const syncRegressionDropStep=bindDesignNumberStep($('hub-evaluation-regression-drop'));
    // Navigation/editor identity stays tab-local. Compare preferences survive
    // closing the tab or browser and do not depend on the chart archive.
    const viewKey='experiment-hub-view-v1';
    const compareKey='experiment-hub-compare-v1';
    function readView(storage,key) {
        try {
            const parsed=JSON.parse(storage.getItem(key)||'null');
            return parsed&&typeof parsed==='object'&&!Array.isArray(parsed)?parsed:null;
        }catch {return null;}
    }
    let savedView={};
    try {savedView=readView(sessionStorage,viewKey)||{};}catch {}
    let durableCompare=null;
    try {durableCompare=readView(localStorage,compareKey);}catch {}
    // Import the legacy tab preferences on the first upgraded load only.
    if(durableCompare)savedView={...savedView,...durableCompare};
    const tabs=['design','evaluations','train','monitor','compare','machines'];
    // Native Hub project navigation is about experiments, not execution adapters.
    // Keep the frozen project IDs for API calls, leases and historical records.
    const standalone=Boolean(document.documentElement.dataset.hubDefaultProject);
    const roleParents=new Map([
        ['tinybrains_rollout','tinybrains'],
        ['courier_lineage','courier'],
        ['bees_rollout','bees_native'],
    ]);
    const roleLabels=new Map([
        ['tinybrains_rollout','Rollout collector'],
        ['courier_lineage','Remote PPO lineage'],
        ['bees_rollout','Simulation actor'],
    ]);
    function primaryProject(id) {
        if(standalone&&id==='bees')return 'bees_native';
        return roleParents.get(id)||id;
    }
    function isExperimentProject(id) {
        return !roleParents.has(id)&&!(standalone&&id==='bees');
    }
    function projectOptions() {
        return (state?.projects||[]).filter(p=>isExperimentProject(p.id)&&
            !(standalone&&p.name==='Native Smoke Test'));
    }
    function projectName(id) {
        const parent=primaryProject(id);
        if(parent==='bees_native')return 'Bees';
        if(parent==='tinybrains')return 'TinyBrains';
        if(parent==='courier')return 'Courier';
        return state?.projects?.find(p=>p.id===parent)?.name||parent;
    }
    function projectJobLabel(job) {
        const role=roleLabels.get(job.project_id);
        const machineId=job.project_id==='bees_rollout'?hubWanHistoricalMachine(job,state?.reservations||[]):job.assigned_machine_id;
        const machine=state?.machines?.find(m=>m.id===machineId);
        return hubJobLabel(job,machine?.name||machineId)+(role?' · '+role:'');
    }
    let project=primaryProject(typeof savedView.project==='string'?
        savedView.project:document.documentElement.dataset.hubDefaultProject||'bees');
    let tab=tabs.includes(savedView.tab)?savedView.tab:'monitor';
    let state=null,editing=null,designSaving=false,draftId=null;
    // Restore a saved editor identity after an explicit Hub reload. Never
    // infer edit identity from a name or browser-restored form text.
    let restoreDesign=savedView.designEditor;
    if(!restoreDesign||restoreDesign.project!==project||
        !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(restoreDesign.id||''))
        restoreDesign=null;
    function newDesignIdentity() {
        const bytes=crypto.getRandomValues(new Uint8Array(16));
        bytes[6]=(bytes[6]&15)|64;bytes[8]=(bytes[8]&63)|128;
        const hex=Array.from(bytes,b=>b.toString(16).padStart(2,'0')).join('');
        return [hex.slice(0,8),hex.slice(8,12),hex.slice(12,16),
            hex.slice(16,20),hex.slice(20)].join('-');
    }
    const savedCompareRuns=new Map(
        Object.entries(savedView.compareRuns||{}).filter(([key,ids])=>
            /^[a-z][a-z0-9_-]{0,47}$/.test(key)&&Array.isArray(ids)&&
            ids.every(id=>typeof id==='string'&&
                (id===''||/^[0-9a-f-]{36}$/.test(id)))));
    const comparisonMetricOverrides=new Map(
        Object.entries(savedView.compareMetrics||{}).filter(([key,metrics])=>
            /^[a-z][a-z0-9_-]{0,47}$/.test(key)&&Array.isArray(metrics)&&
            metrics.every(metric=>
                typeof metric==='string'&&/^metric:[a-z0-9_]{1,100}$/.test(metric))));
    // Persist only explicitly hidden runs. New runs remain visible, and
    // a run's visibility follows its stable job ID rather than chart order.
    const comparisonChartRunVisibility=new Map(
        (Array.isArray(savedView.compareHiddenChartRuns)?savedView.compareHiddenChartRuns:[])
            .filter(key=>typeof key==='string'&&
                /^[a-z][a-z0-9_-]{0,47}\|metric:[a-z0-9_]{1,100}\|[0-9a-f-]{36}$/.test(key))
            .map(key=>[key,false]));
    // Global defaults and explicit chart overrides survive Hub reloads.
    const comparisonCurriculumDefaults=new Map(
        Object.entries(savedView.compareCurriculumDefaults||{}).filter(([key,value])=>
            /^[a-z][a-z0-9_-]{0,47}$/.test(key)&&typeof value==='boolean'));
    const comparisonChartCurriculum=new Map(
        Object.entries(savedView.compareChartCurriculum||{}).filter(([key,value])=>
            /^[a-z][a-z0-9_-]{0,47}\|metric:[a-z0-9_]{1,100}$/.test(key)&&
            typeof value==='boolean'));
    const chartPreferenceKey=/^[a-z][a-z0-9_-]{0,47}\|metric:[a-z0-9_]{1,100}$/;
    const projectPreferenceKey=/^[a-z][a-z0-9_-]{0,47}$/;
    const sampleCount=value=>Number.isSafeInteger(value)&&value>=2&&value<=256;
    const savedMap=(value,keyPattern,valid)=>new Map(
        Object.entries(value||{}).filter(([key,item])=>keyPattern.test(key)&&valid(item)));
    const comparisonChartAverages=savedMap(savedView.compareAverages,chartPreferenceKey,
        value=>typeof value==='boolean');
    const comparisonChartRolling=savedMap(savedView.compareRolling,chartPreferenceKey,
        value=>typeof value==='boolean');
    const comparisonChartRollingSizes=savedMap(savedView.compareRollingSizes,chartPreferenceKey,sampleCount);
    const comparisonChartGlobalSettings=savedMap(savedView.compareGlobalSettings,projectPreferenceKey,
        value=>value&&typeof value.mean==='boolean'&&typeof value.rolling==='boolean'&&
            typeof value.curriculum==='boolean'&&sampleCount(value.samples));
    const comparisonAxes=savedMap(savedView.compareAxes,projectPreferenceKey,
        value=>['steps_completed','elapsed_training_seconds','active_training_time'].includes(value));
    const comparisonRanges=savedMap(savedView.compareRanges,projectPreferenceKey,
        value=>['auto','full','recent'].includes(value));
    const comparisonChartQueries=savedMap(savedView.compareQueries,projectPreferenceKey,
        value=>typeof value==='string'&&value.length<=512);
    const jobMetricChoicesByProject=new Map();
    if(Array.isArray(savedView.beesTrainMetrics)&&savedView.beesTrainMetrics.every(key=>typeof key==='string'&&/^[a-z][a-z0-9_]{0,99}$/.test(key)))
        jobMetricChoicesByProject.set('bees_native',new Set(savedView.beesTrainMetrics));
    function comparePreferences() {
        return {
            compareRuns:Object.fromEntries(savedCompareRuns),
            compareMetrics:Object.fromEntries(comparisonMetricOverrides),
            compareHiddenChartRuns:[...comparisonChartRunVisibility.keys()],
            compareCurriculumDefaults:Object.fromEntries(comparisonCurriculumDefaults),
            compareChartCurriculum:Object.fromEntries(comparisonChartCurriculum),
            compareAverages:Object.fromEntries(comparisonChartAverages),
            compareRolling:Object.fromEntries(comparisonChartRolling),
            compareRollingSizes:Object.fromEntries(comparisonChartRollingSizes),
            compareGlobalSettings:Object.fromEntries(comparisonChartGlobalSettings),
            compareAxes:Object.fromEntries(comparisonAxes),
            compareRanges:Object.fromEntries(comparisonRanges),
            compareQueries:Object.fromEntries(comparisonChartQueries),
            beesTrainMetrics:jobMetricChoicesByProject.has('bees_native')
                ?[...jobMetricChoicesByProject.get('bees_native')]:null,
        };
    }
    // Merge only changed preference entries, so unrelated navigation in a
    // second tab cannot overwrite newer comparison selections.
    let lastCompare=durableCompare?JSON.parse(JSON.stringify(comparePreferences())):null;
    function saveView() {
        const next=comparePreferences();
        try {
            sessionStorage.setItem(viewKey,JSON.stringify({
                project,tab,...next,
                designEditor:editing||draftId?{project,id:editing?.id||draftId}:
                    restoreDesign,
            }));
        }catch {}
        if(lastCompare&&JSON.stringify(lastCompare)===JSON.stringify(next))return;
        try {
            const stored=readView(localStorage,compareKey);
            const merged=stored?{...stored}:{};
            for(const [field,value] of Object.entries(next)) {
                const prior=lastCompare?.[field];
                if(!lastCompare||!stored) {merged[field]=value;continue;}
                if(JSON.stringify(prior)===JSON.stringify(value))continue;
                if(field==='compareHiddenChartRuns') {
                    const result=new Set(merged[field]||[]);
                    for(const key of prior)if(!value.includes(key))result.delete(key);
                    for(const key of value)if(!prior.includes(key))result.add(key);
                    merged[field]=[...result];
                }else if(value&&typeof value==='object'&&!Array.isArray(value)) {
                    const result={...(merged[field]||{})};
                    for(const key of new Set([...Object.keys(prior||{}),...Object.keys(value)])) {
                        if(JSON.stringify(prior?.[key])===JSON.stringify(value[key]))continue;
                        if(Object.hasOwn(value,key))result[key]=value[key];
                        else delete result[key];
                    }
                    merged[field]=result;
                }else merged[field]=value;
            }
            localStorage.setItem(compareKey,JSON.stringify(merged));
            lastCompare=JSON.parse(JSON.stringify(next));
        }catch {} // Session storage remains a fallback if persistence is disabled.
    }
    if(!durableCompare)saveView();
    let initialDesignLoaded=false;
    let comparisonData = null,comparisonProject = null,comparisonError = null;
    const comparisonRequests=new Set();
    let selectionProject = null,previewCandidateKey = null;
    let pipelineKindProject = null;
    let pipelineStageProject = null;
    let pipelineStageKind = null;
    let envArgsTouched = false;
    let lastGpuBindingMachine = null, budgetDraft = null, gpuBudgetDraft = null;
    const stagedMoves=new Map();
    let applyingMoves=false;
    const action = async (route, payload) => {
        const r = await fetch('/api/'+route,{
            method:'POST',
            headers:{'Content-Type':'application/json'},
            body:JSON.stringify(payload),
        });
        const data=await r.json();
        if(!r.ok)throw Error(data.error || r.statusText);
        return data;
    };
    const feedback=(id,message)=>{ $(id).textContent=message; };
    // Replacing native select nodes on each state poll closes an open menu and
    // can silently replace the user's selection, even when nothing changed.
    function refreshSelectOptions(select,options,force=false) {
        const current=[...select.options];
        if(current.length===options.length&&current.every((option,index)=>
            option.value===options[index].value&&
            option.text===options[index].text&&
            option.disabled===options[index].disabled&&
            (!select.multiple||select.id==='hub-compare-metric'||
                option.selected===options[index].selected)))
            return false;
        // Leave an actively edited menu intact until it is closed.
        const picker=select.id==='hub-compare-metric'
            ?$('hub-compare-metric-picker')
            :select.id==='hub-job-metrics' ? $('hub-job-metric-picker'):null;
        if(!force&&(document.activeElement===select||
            picker?.contains(document.activeElement)))return false;
        const previous=select.value;
        select.replaceChildren(...options);
        if(!select.multiple&&[...select.options].some(option=>option.value===previous))
            select.value=previous;
        return true;
    }
    const expandedRecordDetails=new Set();
    function persistDetailsOpen(details,key) {
        details.open=expandedRecordDetails.has(key);
        details.addEventListener('toggle',()=>{
            if(!details.isConnected)return;
            if(details.open)expandedRecordDetails.add(key);
            else expandedRecordDetails.delete(key);
        });
    }
    function recordDetail(key,label,message) {
        const details=document.createElement('details');
        persistDetailsOpen(details,key);
        const summary=document.createElement('summary');
        summary.textContent=label;
        const description=document.createElement('p');
        description.textContent=message;
        details.append(summary,description);
        return details;
    }
    function energyUsageDetail(job) {
        const energy=job.energy_usage;
        if(!energy)return null;
        const fmt=(v,unit)=>Number.isFinite(v)
            ?Number(v).toLocaleString(undefined,{maximumFractionDigits:2})+' '+unit:'unavailable';
        const details=document.createElement('details');
        persistDetailsOpen(details,'job-energy:'+job.id);
        const heading=document.createElement('summary');
        heading.textContent='Measured energy: '+fmt(energy.measured_wh,'Wh')+
            ' · coverage '+fmt(energy.coverage_pct,'%');
        details.append(heading);
        const line=text=>{
            const p=document.createElement('p');
            p.textContent=text;
            details.append(p);
        };
        line('CPU packages and bound physical GPUs, not wall electricity or per-process power. '+
            'Unmeasured sensors and gaps are excluded; no historical power is invented.');
        line('Measured total '+fmt(energy.measured_wh,'Wh')+' · '+
            fmt(energy.measured_wh===null?null:energy.measured_wh/1000,'kWh')+
            ' · average '+fmt(energy.average_measured_power_w,'W')+
            ' · approximate sampled peak '+fmt(energy.peak_measured_power_w,'W')+
            ' · measured continuation lineage '+fmt(energy.lineage_measured_wh,'Wh'));
        line('Retained observations: '+new Date(energy.first_observed_at).toLocaleString()+
            ' – '+new Date(energy.last_observed_at).toLocaleString()+
            ' · unobserved machine time '+fmt(energy.unobserved_machine_seconds,'s')+
            (energy.missing_member_count?' · '+energy.missing_member_count+' assigned member(s) without energy history':''));
        if(job.project_id==='bees_native')
            line('Efficiency: '+fmt(energy.steps_per_wh,'steps/Wh')+' · '+
                fmt(energy.kwh_per_billion_steps,'kWh/billion steps')+
                ' · compare only matching measurement coverage.');
        for(const machine of energy.machines||[]) {
            const name=state.machines.find(m=>m.id===machine.machine_id)?.name||machine.machine_id;
            line(name+': '+fmt(machine.measured_wh,'Wh')+
                ' · CPU '+fmt(machine.cpu_wh,'Wh')+' · GPUs '+fmt(machine.gpu_wh,'Wh')+
                ' · coverage '+fmt(machine.coverage_pct,'%'));
            for(const gpu of machine.gpu_devices||[])
                line('GPU '+gpu.pci_address+': '+fmt(gpu.measured_wh,'Wh')+
                    ' · coverage '+fmt(gpu.coverage_pct,'%'));
        }
        for(const stage of energy.stages||[])line('Curriculum stage '+stage.stage+
            ': '+fmt(stage.measured_wh,'Wh'));
        if(energy.unassigned_stage_wh>0)
            line('Energy not assigned to a stage: '+fmt(energy.unassigned_stage_wh,'Wh'));
        return details;
    }
    function recordHeading(text) {
        const strong=document.createElement('strong');
        strong.textContent=text;
        return strong;
    }
    function placementObservedLoad(place) {
        if(!place.capacity_fits)return '';
        if(place.suggested_gpus?.length===1) {
            const vram=Number.isSafeInteger(place.observed_gpu_free_vram_mb)
                ?' · '+place.observed_gpu_free_vram_mb+' MiB physical GPU free':'';
            const activity=Number.isFinite(place.observed_gpu_busy_pct)
                ?' · '+place.observed_gpu_busy_pct+'% GPU busy':'';
            return vram+activity;
        }
        if(place.suggested_gpus?.length>1&&
            Array.isArray(place.observed_gpu_devices)) {
            return place.observed_gpu_devices.map(g=>(
                ' · '+g.id+
                (Number.isFinite(g.busy_pct)?' '+g.busy_pct+'% busy':'')+
                (Number.isSafeInteger(g.physical_free_vram_mb)
                    ?' '+g.physical_free_vram_mb+' MiB physical free':'')
            )).join('');
        }
        return Number.isFinite(place.observed_host_cpu_busy_pct)
            ?' · '+place.observed_host_cpu_busy_pct.toFixed(1)+'% host CPU busy':'';
    }
    const capacityAllocationMessages=new Map();
    function allocationBlocks(results) {
        const blocked=results.filter(item=>item.status==='insufficient_capacity');
        const counts=new Map();
        for(const item of blocked) {
            const reason=item.reason||'Insufficient capacity.';
            counts.set(reason,(counts.get(reason)||0)+1);
        }
        return [...counts].map(([reason,count])=>count+' blocked: '+reason)
            .join(' · ');
    }
    function cell(tr, value) {
        const td=document.createElement('td');
        td.textContent=String(value);
        tr.append(td);
        return td;
    }
    function button(label, onClick) {
        const b=document.createElement('button');
        b.type='button';b.textContent=label;b.addEventListener('click',onClick);
        return b;
    }
    function selectedMoveDestination(job) {
        const destination=state.machines.find(m=>m.id===$('hub-job-machine').value);
        if(destination&&destination.id!==job.assigned_machine_id)return destination;
        feedback('hub-job-allocate-message','Choose a different preferred machine above.');
        return null;
    }
    function renderStagedMoves() {
        const list=$('hub-claim-moves');
        list.replaceChildren();
        for(const [id,move] of stagedMoves) {
            const row=document.createElement('li');
            row.append(document.createTextNode(move.label+' '),
                button('Remove',()=>{stagedMoves.delete(id);renderStagedMoves();}));
            list.append(row);
        }
        $('hub-apply-claim-moves').disabled=applyingMoves||!stagedMoves.size;
    }
    // The visual pipeline editor only selects saved configurations. It
    // cannot supply executable paths or authorize a native process.
    function addPipelineStage() {
        const container=$('hub-pipeline-rows');
        if(container.children.length>=16)return;
        const row=document.createElement('div');
        row.className='hub-pipeline-stage';
        const configLabel=document.createElement('label');
        const select=document.createElement('select');
        select.className='hub-pipeline-config';
        configLabel.append(select);
        const resourceLabel=document.createElement('label');
        resourceLabel.textContent='Requested CPU/RAM/GPU resources (JSON)';
        const resources=document.createElement('input');
        resources.type='text';
        resources.className='hub-pipeline-resources';
        try {
            resources.value=JSON.stringify(JSON.parse($('hub-job-resources').value));
        }catch(error){
            resources.value='{"cpus":2,"ram_mb":2048,"gpu_count":0}';
        }
        resourceLabel.append(resources);
        const curriculumLabel=document.createElement('label');
        curriculumLabel.className='hub-pipeline-curriculum-label';
        const curriculum=document.createElement('input');
        curriculum.type='checkbox';
        curriculum.className='hub-pipeline-curriculum';
        curriculumLabel.append(curriculum,
            document.createTextNode(' Curriculum stage (world size, food supply, energy or other policy-compatible conditions)'));
        const remove=button('Remove',()=>{
            if(container.children.length<=2)return;
            row.remove();
            renderPipelineStages();
        });
        const resourceGroup=document.createElement('div');
        resourceGroup.append(resourceLabel,curriculumLabel);
        row.append(configLabel,resourceGroup,remove);
        container.append(row);
    }
    function renderPipelineStages() {
        const rows=[...$('hub-pipeline-rows').children];
        const checkpointPipeline=['tinybrains','courier','bees_native'].includes(project)&&
            $('hub-pipeline-kind').value==='continuation';
        const configs=(state?.configurations||[]).filter(c=>c.active!==false&&(
            checkpointPipeline?c.project_id===project:
                isExperimentProject(c.project_id)&&!['bees','ants'].includes(c.project_id)));
        const relationship=$('hub-pipeline-kind').value;
        const sameSelection=pipelineStageProject===project&&
            pipelineStageKind===relationship;
        for(const [i,row] of rows.entries()) {
            const label=row.firstElementChild;
             const select=row.querySelector('select');
            const caption=(relationship==='batch'?'Trial ':'Stage ')+(i+1)+
                ' saved configuration';
            if(label.firstChild?.nodeType===Node.TEXT_NODE)
                label.firstChild.textContent=caption;
            else label.insertBefore(document.createTextNode(caption),select);
            const old=select.value;
            refreshSelectOptions(select,configs.map(c=>new Option(
                (checkpointPipeline?'':projectName(c.project_id)+' · ')+
                    c.name+' · revision '+c.revision,c.id)));
            const suggested=configs.find(c=>c.project_id===project);
            if(sameSelection&&configs.some(c=>c.id===old))
                select.value=old;
            else if(suggested)select.value=suggested.id;
            const curriculum=row.querySelector('.hub-pipeline-curriculum');
            const curriculumLabel=row.querySelector('.hub-pipeline-curriculum-label');
            curriculumLabel.hidden=!(checkpointPipeline&&project==='courier'&&
                (i>0||Boolean($('hub-pipeline-predecessor').value)));
            if(curriculumLabel.hidden)curriculum.checked=false;
            row.querySelector('button').disabled=rows.length<=2;
        }
        pipelineStageProject=project;
        pipelineStageKind=relationship;
        $('hub-pipeline-add').disabled=['bees','ants'].includes(project)||rows.length>=16;
        $('hub-pipeline-queue').disabled=['bees','ants'].includes(project)||
            rows.length<2||!configs.length;
    }
    // Build capacity bundles from the same saved project configurations and
    // authenticated machine choices used by normal job Start. A bundle never
    // transmits arbitrary executable paths or worker network endpoints.

    // Reserve one native Bees learner plus a fixed remote Unity actor group.
    // The Hub's existing resource-bundle controls handle later Start/Stop.
    // No browser field supplies an executable, authentication key or port.
    let beesWanUiReady=false;
    function wanLearnerSelection(config,machine_id) {
        if($('hub-job-configuration').value!==config.id)
            throw Error('Select the same saved WAN learner configuration in the Train form above to review its metrics and checkpoint.');
        const predecessor=$('hub-job-predecessor').value;
        const runName=$('hub-job-run-name').value.trim();
        if(predecessor) {
            const parent=state.jobs.find(j=>j.id===predecessor);
            if(!parent?.capacity_released_at||parent.assigned_machine_id!==machine_id||
                !/^[a-f0-9]{64}$/.test(String(parent.checkpoint_model_sha256||'')))
                throw Error('Select a verified released predecessor on the original learner machine.');
            const host=state.machines.find(m=>m.id===machine_id);
            if(!(parent.frozen_parameters?.wan_actors>0)&&
                host?.design_catalog?.bees_native?.local_to_wan_continuation!==true)
                throw Error('Rebuild and activate the current Bees runtime before continuing a local checkpoint as a WAN group.');
        }
        return {configuration_id:config.id,expected_revision:config.revision,machine_id,
            metric_selection:selectedJobMetrics(),
            ...(predecessor?{continuation_of_job_id:predecessor}:{}),
            ...(runName?{run_name:runName}:{})};
    }
    function wanLineageConfirmation(config,learner) {
        const parent=state.jobs.find(j=>j.id===learner.continuation_of_job_id);
        return newLineageWarning(learner.continuation_of_job_id,config.parameters)+
            'Freeze '+config.name+' revision '+config.revision+
            (learner.run_name?' as run "'+learner.run_name+'"':'')+
            (parent?' as an exact checkpoint continuation of '+(parent.run_name||parent.configuration_name)+
                ' ('+parent.id.slice(-8)+'). ':' as a new independent run. ');
    }
    function beesWanGroupUi() {
        if(beesWanUiReady)return;
        beesWanUiReady=true;
        const panel=document.createElement('section');
        panel.id='hub-bees-wan-group';
        panel.className='hub-standalone';
        panel.innerHTML='<h4>Bees Unity — distributed WAN training</h4>'+
            '<p class="muted">Reserve one authoritative MA-POCA learner and 1–64 independently leased Unity actors. '+
            'Automatically provisioned actors connect directly over Tailnet; previously enrolled actors may use a pinned SSH forward. '+
            'Uses the Run name, Continue previous job and metric selection from the Train form above. Select the machines and resources; training starts automatically.</p>'+
            '<div class="hub-controls">'+
            '<label>Saved WAN learner <select id="hub-bees-wan-config"></select></label>'+
            '<label>Learner machine <select id="hub-bees-wan-learner"></select></label>'+
            '<label>Learner CPUs <input id="hub-bees-wan-learner-cpus" type="number" min="1" max="256" value="8"></label>'+
            '<label>Learner RAM (MiB) <input id="hub-bees-wan-learner-ram" type="number" min="128" value="16384"></label>'+
            '<label>Learner exclusive GPUs <select id="hub-bees-wan-learner-gpus"><option value="0">CPU</option><option value="1" selected>1 GPU</option><option value="2">2 GPUs (separate inference)</option></select></label></div>'+
            '<div id="hub-bees-wan-actors"></div>'+
            '<div class="hub-controls"><button type="button" id="hub-bees-wan-add">Add remote actor</button>'+
            '<button type="button" id="hub-bees-wan-reserve">Start distributed training</button>'+
            '<button type="button" id="hub-bees-wan-auto">Auto-select actors and start</button>'+
            '<label><input type="checkbox" id="hub-bees-wan-auto-gpus"> Allow qualified remote GPUs</label></div>'+
            '<p id="hub-bees-wan-availability" class="muted" role="status"></p>'+
            '<p id="hub-bees-wan-result" class="hub-notice" role="status"></p>'+
            '<h4>Distributed Bees jobs — status and stop</h4>'+
            '<p id="hub-bees-wan-bundle-message" class="hub-notice" role="status"></p>'+
            '<div id="hub-bees-wan-bundles"></div>';
        $('hub-resource-bundle-rows').parentElement.insertAdjacentElement('beforebegin',panel);
        $('hub-bees-wan-add').addEventListener('click',()=>{
            addBeesWanActor();
            renderBeesWanGroup();
        });
        $('hub-bees-wan-auto').addEventListener('click',async()=>{
            try {
                const config=state.configurations.find(c=>c.active!==false&&c.id===$('hub-bees-wan-config').value);
                const machine_id=$('hub-bees-wan-learner').value;
                if(!config||!machine_id)throw Error('Select a saved WAN learner and machine.');
                const learner=wanLearnerSelection(config,machine_id);
                if(['hub-bees-wan-learner-cpus','hub-bees-wan-learner-ram','hub-bees-wan-learner-gpus']
                    .some(id=>String($(id).value).trim()===''))
                    throw Error('Complete the missing learner resource allocation before starting.');
                const actorCount=$('hub-bees-wan-actors').children.length;
                if(actorCount<1||actorCount>64)throw Error('Add 1–64 remote actor rows for this job.');
                if(!confirm(wanLineageConfirmation(config,learner)+'Automatically select and start '+actorCount+
                    ' compatible actor machines using their available resources and the selected GPU permission?'))return;
                const result=await action('hub/distributed/bees',{
                    confirm_queue:true,auto_cpu_actors:true,actor_count:actorCount,
                    allow_actor_gpus:$('hub-bees-wan-auto-gpus').checked,
                    learner:{...learner,
                        resources:{cpus:Number($('hub-bees-wan-learner-cpus').value),
                            ram_mb:Number($('hub-bees-wan-learner-ram').value),
                            gpu_count:Number($('hub-bees-wan-learner-gpus').value)}},
                });
                feedback('hub-bees-wan-result','Submitted '+result.members.length+' workers for training. Each starts automatically.');
                await reload();
            }catch(error){
                feedback('hub-bees-wan-result',String(error.message||error));
            }
        });
        $('hub-bees-wan-config').addEventListener('change',()=>{
            $('hub-job-configuration').value=$('hub-bees-wan-config').value;
            $('hub-job-configuration').dispatchEvent(new Event('change'));
            renderBeesWanGroup();
        });
        $('hub-bees-wan-learner').addEventListener('change',renderBeesWanGroup);
        $('hub-bees-wan-reserve').addEventListener('click',async()=>{
            try {
                const config=state.configurations.find(c=>c.active!==false&&c.id===$('hub-bees-wan-config').value);
                const learnerMachine=$('hub-bees-wan-learner').value;
                const rows=[...$('hub-bees-wan-actors').children];
                if(!config||!learnerMachine||!rows.length||rows.length>64)
                    throw Error('Choose a saved Bees learner and 1–64 remote machines for this job.');
                const budget=(cpu,ram,gpu)=>{
                    if([cpu,ram,gpu].some(value=>String(value).trim()===''))
                        throw Error('Complete the missing CPU, RAM or GPU allocation before starting.');
                    return {cpus:Number(cpu),ram_mb:Number(ram),gpu_count:Number(gpu)};
                };
                const machines=new Set([learnerMachine]);
                const actors=rows.map(row=>{
                    const machine_id=row.querySelector('.hub-bees-wan-machine').value;
                    if(!machine_id||machines.has(machine_id))
                        throw Error('Every WAN actor requires a distinct machine, separate from the learner.');
                    machines.add(machine_id);
                    const gpu=row.querySelector('.hub-bees-wan-gpus').value;
                    const host=state?.machines?.find(m=>m.id===machine_id);
                    if(gpu==='1'&&host?.agent_platform==='win32'&&
                        host.design_catalog?.bees_rollout?.cuda_enabled!==true)
                        throw Error('Selected Windows Bees actor has not enrolled a CUDA-enabled runtime.');
                    const resources=budget(row.querySelector('.hub-bees-wan-cpus').value,
                        row.querySelector('.hub-bees-wan-ram').value,gpu);
                    const requested=Number(row.querySelector('.hub-bees-wan-envs').value);
                    if(!Number.isSafeInteger(requested)||requested<1)
                        throw Error('Enter the missing or invalid Unity player population.');
                    const adaptive=row.querySelector('.hub-bees-wan-adaptive').checked;
                    // The input is already physical players, not arenas.
                    // Budget grouped players conservatively without dividing
                    // their count by arena density a second time.
                    const density=resources.ram_mb>=4096?Math.min(8,Math.max(1,Math.floor(resources.cpus/2))):1;
                    const safeStart=Math.min(resources.cpus,
                        Math.floor((resources.ram_mb-2048)/(density>1?4096:2048)));
                    const original=row._duplicatedWanActor;
                    // Preserve the exact frozen initial layout until the
                    // operator changes a capacity or device control.
                    const same=original&&original.machine_id===machine_id&&
                        original.envs===requested&&original.adaptive===adaptive&&
                        original.cpus===resources.cpus&&original.ram_mb===resources.ram_mb&&
                        original.gpu_count===resources.gpu_count;
                    if(!same&&adaptive&&safeStart<1)throw Error('Adaptive actor requires sufficient CPU and RAM capacity.');
                    return {
                        machine_id,resources,
                        envs:same?original.envs:adaptive?
                            Math.min(requested,safeStart):requested,
                        ...(adaptive?{auto_envs:true}:{}),
                        ...(same&&Number.isSafeInteger(original.actor_processes)?
                            {actor_processes:original.actor_processes}:{}),
                        device:gpu==='1'?'cuda':'cpu',
                    };
                });
                const learner=wanLearnerSelection(config,learnerMachine);
                if(!confirm(wanLineageConfirmation(config,learner)+'Start the selected Bees learner and '+actors.length+
                    ' remote Unity actors on '+machines.size+
                    ' machines?'))return;
                const result=await action('hub/distributed/bees',{
                    confirm_queue:true,
                    learner:{
                        ...learner,
                        resources:budget($('hub-bees-wan-learner-cpus').value,
                            $('hub-bees-wan-learner-ram').value,
                            $('hub-bees-wan-learner-gpus').value),
                    },
                    actors,
                });
                feedback('hub-bees-wan-result',
                    'Submitted '+result.members.length+' native jobs in group '+
                    result.bundle_id.slice(-8)+'. Workers start automatically.');
                await reload();
            }catch(error){
                feedback('hub-bees-wan-result',String(error.message||error));
            }
        });
        addBeesWanActor();
    }
    function addBeesWanActor() {
        const parent=$('hub-bees-wan-actors');
        if(parent.children.length>=64)return;
        const row=document.createElement('div');
        row.className='hub-pipeline-stage';
        row.innerHTML='<label>Remote machine <select class="hub-bees-wan-machine"></select></label>'+
            '<label>Unity players (initial maximum if adaptive) <input class="hub-bees-wan-envs" type="number" min="1" max="512" value="4"></label>'+
            '<label><input class="hub-bees-wan-adaptive" type="checkbox" checked> Adaptive arena and actor capacity</label>'+
            '<label>CPUs <input class="hub-bees-wan-cpus" type="number" min="1" value="4"></label>'+
            '<label>RAM (MiB) <input class="hub-bees-wan-ram" type="number" min="128" value="8192"></label>'+
            '<label>GPU <select class="hub-bees-wan-gpus"><option value="0">CPU</option>'+
            '<option value="1">1 exclusive GPU</option></select></label>'+
            '<button type="button" class="hub-bees-wan-remove">Remove</button>';
        row.querySelector('.hub-bees-wan-machine').addEventListener('change',()=>{
            const target=row.querySelector('.hub-bees-wan-machine').value;
            const host=state?.machines?.find(m=>m.id===target);
            if(host?.agent_platform==='win32'&&
                host.design_catalog?.bees_rollout?.cuda_enabled!==true)
                row.querySelector('.hub-bees-wan-gpus').value='0';
            renderBeesWanGroup();
        });
        row.querySelector('.hub-bees-wan-remove').addEventListener('click',()=>{
            row.remove();renderBeesWanGroup();
        });
        parent.append(row);
        return row;
    }
    // Keep a requested machine visible during release activation, even
    // if its current catalog is not eligible. Never substitute a host.
    function wanMachineOptions(options,requested,missing=false) {
        if(missing&&!requested) {
            const prompt=new Option('Select original or replacement machine','');
            prompt.disabled=true;
            options.unshift(prompt);
        }
        if(requested&&!options.some(option=>option.value===requested)) {
            const machine=state?.machines?.find(m=>m.id===requested);
            const unavailable=new Option((machine?.name||requested)+' ('+requested+' · unavailable)',requested);
            unavailable.disabled=true;
            options.push(unavailable);
        }
        return options;
    }
    function duplicateBeesWanGroup(learner) {
        selectTab('train');
        try {
            const bundle=learner.resource_bundle;
            const members=(state.jobs||[]).filter(j=>bundle?.id&&j.resource_bundle?.id===bundle.id)
                .sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index);
            const actors=members.slice(1);
            if(members[0]?.id!==learner.id||learner.project_id!=='bees_native'||
                !actors.length||actors.length>64||members.length!==bundle.size||
                !members.every((j,i)=>j.resource_bundle.index===i+1&&j.resource_bundle.size===bundle.size)||
                actors.some(j=>j.project_id!=='bees_rollout'||j.frozen_parameters?.learner_job_id!==learner.id))
                throw Error('The original WAN group is incomplete; its allocation cannot be duplicated.');
            const config=state.configurations.find(c=>c.id===learner.configuration_id&&
                c.project_id==='bees_native'&&c.active!==false);
            if(!config)throw Error('The original saved Design is no longer available. Select a saved Bees Design and reserve manually.');
            const ids=members.map(j=>hubWanHistoricalMachine(j,state.reservations||[]));
            const missing=[],seen=new Set();
            for(const [index,id] of ids.entries()) {
                if(!id||seen.has(id)) {
                    ids[index]='';
                    missing.push(index===0?'learner machine':'actor '+index+' machine');
                }else seen.add(id);
            }
            const allocations=members.map((job,index)=>{
                const label=index===0?'learner':'actor '+index;
                const p=job.frozen_parameters||{},b=job.resources||{};
                const field=(value,key,min,max=Number.MAX_SAFE_INTEGER)=>{
                    if(Number.isSafeInteger(value)&&value>=min&&value<=max)return value;
                    missing.push(label+' '+key);return '';
                };
                return {machine_id:ids[index],cpus:field(b.cpus,'CPUs',1),
                    ram_mb:field(b.ram_mb,'RAM',128),gpu_count:field(b.gpu_count,'GPUs',0,index===0?2:1),
                    ...(index?{envs:field(p.envs,'Unity players',1),adaptive:p.auto_envs===true,
                        actor_processes:p.actor_processes}:{})};
            });
            const trainConfig=$('hub-job-configuration');
            if(![...trainConfig.options].some(o=>o.value===config.id))
                throw Error('The original Design is not available in Train.');
            trainConfig.value=config.id;
            for(const option of [...trainConfig.options])
                if(option.value.startsWith('frozen-job:'))option.remove();
            $('hub-job-run-name').value='';
            $('hub-job-resources').value=JSON.stringify(learner.resources||{},null,2);
            const preferred=$('hub-job-machine');
            preferred.value=[...preferred.options].some(o=>o.value===ids[0])?ids[0]:'';
            const predecessor=learner.continuation_of_job_id||learner.after_job_id;
            const parent=state.jobs.find(j=>j.id===predecessor);
            const parentSelect=$('hub-job-predecessor');
            const reusable=parent?.capacity_released_at&&parent.assigned_machine_id===ids[0]&&
                /^[a-f0-9]{64}$/.test(String(parent.checkpoint_model_sha256||''))&&
                [...parentSelect.options].some(o=>o.value===predecessor);
            parentSelect.value=reusable?predecessor:'';
            jobMetricChoicesByProject.set(project,new Set(learner.metric_selection||[]));
            saveView();
            renderJobMetricSelection(true);
            renderCurriculumChoice();
            renderDistributedGroup();
            beesWanGroupUi();
            const owner=$('hub-bees-wan-learner');
            $('hub-bees-wan-config').value=config.id;
            $('hub-bees-wan-learner-cpus').value=allocations[0].cpus;
            $('hub-bees-wan-learner-ram').value=allocations[0].ram_mb;
            $('hub-bees-wan-learner-gpus').value=allocations[0].gpu_count;
            $('hub-bees-wan-auto-gpus').checked=allocations.slice(1).some(a=>a.gpu_count>0);
            $('hub-bees-wan-actors').replaceChildren();
            refreshSelectOptions(owner,wanMachineOptions([...owner.options].filter(o=>!o.disabled),ids[0],!ids[0]),true);
            owner.value=ids[0];
            for(const original of allocations.slice(1)) {
                const row=addBeesWanActor();
                row._duplicatedWanActor=original;
                const machine=row.querySelector('.hub-bees-wan-machine');
                machine.append(...wanMachineOptions([],original.machine_id,!original.machine_id));
                machine.value=original.machine_id;
                row.querySelector('.hub-bees-wan-envs').value=original.envs;
                row.querySelector('.hub-bees-wan-adaptive').checked=original.adaptive;
                row.querySelector('.hub-bees-wan-cpus').value=original.cpus;
                row.querySelector('.hub-bees-wan-ram').value=original.ram_mb;
                row.querySelector('.hub-bees-wan-gpus').value=original.gpu_count;
            }
            renderBeesWanGroup();
            const message='Duplicated WAN group '+bundle.id.slice(-8)+' into Train. No resources reserved or jobs started. '+
                (config.revision!==learner.configuration_revision?
                    'Design revision changed from '+learner.configuration_revision+' to '+config.revision+
                    '; review the current saved Design before reserving. ':'')+
                (predecessor&&!reusable?'Original predecessor is unavailable; select a verified checkpoint to continue. ':
                    reusable?'Original predecessor selected; select a newer verified checkpoint if continuing the latest run. ':'')+
                (missing.length?'Only these historical fields require selection: '+missing.join(', ')+'. ':'')+
                'Enter a run name and review the restored allocation.';
            feedback('hub-job-message',message);
            feedback('hub-bees-wan-result',message);
            $('hub-bees-wan-group').scrollIntoView({block:'start'});
        }catch(error){
            feedback('hub-job-message',String(error.message||error));
            feedback('hub-bees-wan-result',String(error.message||error));
        }
    }
    function renderBeesWanGroup() {
        if(!beesWanUiReady)return;
        const panel=$('hub-bees-wan-group');
        panel.hidden=project!=='bees_native';
        if(panel.hidden)return;
        const configs=(state?.configurations||[]).filter(c=>c.active!==false&&c.project_id==='bees_native');
        const selected=$('hub-bees-wan-config'),previous=selected.value;
        refreshSelectOptions(selected,configs.map(c=>
            new Option(c.name+' · revision '+c.revision,c.id)));
        const trainConfig=$('hub-job-configuration').value;
        if(configs.some(c=>c.id===trainConfig))selected.value=trainConfig;
        else if(configs.some(c=>c.id===previous))selected.value=previous;
        const config=configs.find(c=>c.id===selected.value);
        const members=state?.machines||[];
        const unavailable=(machine,role)=>{
            if(!config)return 'Select a saved WAN Design.';
            if(machine.status!=='connected')return 'Offline';
            if(!['linux','win32'].includes(machine.agent_platform)||
                role==='bees_native'&&machine.agent_platform!=='linux')return 'Unsupported OS for this role';
            if(machine.local_executor_enabled!==true)return 'Native execution unavailable';
            if(!machine.installed_projects?.includes(role))return 'Bees runtime not installed';
            if(machine.software_update_blocked===true)return 'Software update in progress';
            if(machine.native_preflight_passed!==true)return machine.native_preflight_reason||'Native preflight incomplete';
            if(machine.agent_platform==='linux'&&(
                machine.execution_capabilities?.cgroup_v2_detected!==true||
                !['cpu','memory'].every(cap=>machine.execution_capabilities?.cgroup_controllers?.includes(cap))))
                return 'CPU/RAM isolation unavailable';
            const pin=machine.design_catalog?.[role];
            if(!pin)return 'No trusted Bees runtime advertised';
            if(pin.activation_status&&pin.activation_status!=='active')return 'Unity activation '+pin.activation_status;
            const fields=role==='bees_native'?
                ['worker_sha256','worker_payload_sha256','wan_release_sha256',
                    'trainer_sha256','runtime_version','wan_key_fingerprint']:
                ['wan_release_sha256','trainer_sha256','runtime_version','wan_key_fingerprint'];
            if(fields.some(key=>pin[key]!==config.parameters[key]))
                return 'Runtime differs from saved Design (Design '+String(config.parameters.wan_release_sha256||'unassigned').slice(0,12)+
                    ', installed '+String(pin.wan_release_sha256||'unassigned').slice(0,12)+')';
            return '';
        };
        const learner=$('hub-bees-wan-learner'),prior=learner.value;
        const learners=members.filter(machine=>!unavailable(machine,'bees_native'));
        const ramLabel=machine=>Number.isSafeInteger(machine.reported_available_ram_mb)
            ?' · '+machine.reported_available_ram_mb.toLocaleString()+' MiB available':'';
        refreshSelectOptions(learner,wanMachineOptions(learners.map(machine=>
            new Option(machine.name+' ('+machine.id+ramLabel(machine)+')',machine.id)),prior,
            !prior&&[...learner.options].some(option=>option.value===''&&option.disabled)));
        if(prior&&[...learner.options].some(option=>option.value===prior))learner.value=prior;
        const owner=learners.find(machine=>machine.id===learner.value);
        const actorUnavailable=machine=>{
            const reason=unavailable(machine,'bees_rollout');
            if(reason)return reason;
            if(!owner)return 'Select a compatible learner first';
            if(machine.id===owner.id)return 'Selected learner';
            const pin=machine.design_catalog.bees_rollout;
            if(pin.wan_forward_managed===true&&pin.wan_target_machine_id!==owner.id||
                pin.wan_direct_host&&(pin.wan_direct_host!==owner.design_catalog.bees_native.wan_tailnet_host||
                    pin.wan_direct_port!==owner.design_catalog.bees_native.wan_broker_port))
                return 'Broker route differs from selected learner';
            return '';
        };
        const actors=members.filter(machine=>!actorUnavailable(machine));
        const learnerNotes=members.filter(machine=>machine.installed_projects?.includes('bees_native')||
            machine.design_catalog?.bees_native).map(machine=>[machine,unavailable(machine,'bees_native')]);
        const actorNotes=members.filter(machine=>machine.id!==owner?.id&&
            (machine.installed_projects?.includes('bees_rollout')||machine.design_catalog?.bees_rollout||
                state?.machine_software_requests?.[machine.id]?.includes('bees')))
            .map(machine=>[machine,actorUnavailable(machine)]);
        const notes=[...learnerNotes,...actorNotes].filter(([,reason])=>reason)
            .map(([machine,reason])=>machine.name+': '+reason);
        const actorCount=$('hub-bees-wan-actors').children.length;
        $('hub-bees-wan-availability').textContent=!config?'Save a Bees Design first.':
            (!learners.length?'No compatible learner. Use the current Unity build in Design and save. ':'' )+
            (actors.length<actorCount?'Eligible actors: '+actors.length+' of '+actorCount+' requested for this job. ':'')+
            notes.join(' · ');
        for(const row of $('hub-bees-wan-actors').children) {
            const input=row.querySelector('.hub-bees-wan-machine');
            const value=input.value;
            refreshSelectOptions(input,wanMachineOptions(actors.map(machine=>
                new Option(machine.name+' ('+machine.id+' · '+
                    (machine.agent_platform==='win32'
                        ?machine.design_catalog.bees_rollout.cuda_enabled
                            ?'Windows CUDA ready':'Windows CPU only'
                        :'Linux')+' · '+
                    (machine.design_catalog.bees_rollout.wan_direct_host
                        ?'direct Tailnet':machine.design_catalog.bees_rollout.wan_forward_managed
                        ?'managed SSH':'manual forward')+ramLabel(machine)+')',machine.id)),value,
                !value&&[...input.options].some(option=>option.value===''&&option.disabled)));
            if(value&&[...input.options].some(option=>option.value===value))input.value=value;
        }
        $('hub-bees-wan-add').disabled=
            $('hub-bees-wan-actors').children.length>=64;
        const selectedIds=[...$('hub-bees-wan-actors').children].map(row=>row.querySelector('.hub-bees-wan-machine').value);
        $('hub-bees-wan-reserve').disabled=!config||!owner||actorCount<1||
            actors.length<actorCount||new Set(selectedIds).size!==actorCount||
            !selectedIds.every(id=>actors.some(machine=>machine.id===id));
        $('hub-bees-wan-auto').disabled=!config||!owner||actorCount<1||actors.length<actorCount;
        $('hub-bees-wan-auto').textContent='Auto-select '+actorCount+' actor'+(actorCount===1?'':'s')+' and start';
    }
    function addResourceBundleMember() {
        const container=$('hub-resource-bundle-rows');
        if(container.children.length>=16)return;
        const row=document.createElement('div');
        row.className='hub-pipeline-stage';
        const configLabel=document.createElement('label');
        const configCaption=document.createElement('span');
        configCaption.className='hub-bundle-caption';
        const config=document.createElement('select');
        config.className='hub-bundle-config';
        config.addEventListener('change',renderResourceBundleMembers);
        configLabel.append(configCaption,config);
        const machineLabel=document.createElement('label');
        const machineCaption=document.createElement('span');
        machineCaption.className='hub-bundle-caption';
        const machine=document.createElement('select');
        machine.className='hub-bundle-machine';
        machineLabel.append(machineCaption,machine);
        const resourceLabel=document.createElement('label');
        resourceLabel.textContent='Fixed CPU/RAM/GPU budget (JSON)';
        const resources=document.createElement('input');
        resources.type='text';
        resources.className='hub-bundle-resources';
        try{
            resources.value=JSON.stringify(JSON.parse($('hub-job-resources').value));
        }catch(error){
            resources.value='{"cpus":2,"ram_mb":2048,"gpu_count":0}';
        }
        resourceLabel.append(resources);
        const remove=button('Remove',()=>{
            if(container.children.length<=2)return;
            row.remove();
            renderResourceBundleMembers();
        });
        row.append(configLabel,machineLabel,resourceLabel,remove);
        container.append(row);
    }
    function renderResourceBundleMembers() {
        const rows=[...$('hub-resource-bundle-rows').children];
        const configs=(state?.configurations||[]).filter(c=>c.active!==false&&
            isExperimentProject(c.project_id)&&!['bees','ants'].includes(c.project_id));
        const machines=state?.machines||[];
        for(const [i,row] of rows.entries()) {
            const captions=row.querySelectorAll('.hub-bundle-caption');
            const config=row.querySelector('.hub-bundle-config');
            const machine=row.querySelector('.hub-bundle-machine');
            const oldConfig=config.value,oldMachine=machine.value;
            captions[0].textContent='Member '+(i+1)+' saved configuration';
            captions[1].textContent='Machine';
            refreshSelectOptions(config,configs.map(c=>new Option(
                projectName(c.project_id)+' · '+c.name+' · revision '+c.revision,c.id)));
            if(configs.some(c=>c.id===oldConfig))config.value=oldConfig;
            else {
                const own=configs.find(c=>c.project_id===project);
                if(own)config.value=own.id;
            }
            const selected=configs.find(c=>c.id===config.value);
            const eligible=machines.filter(m=>
                m.status==='connected'&&m.local_executor_enabled===true&&
                (m.native_preflight_passed===true&&
                    m.installed_projects?.includes(selected?.project_id)||
                    ['courier','tinybrains'].includes(selected?.project_id)&&
                    !m.installed_projects?.includes(selected.project_id)&&
                    (m.agent_platform==='win32'||m.agent_platform==='linux'&&
                        m.execution_capabilities?.cgroup_v2_detected===true&&
                        ['cpu','memory'].every(c=>
                            m.execution_capabilities?.cgroup_controllers?.includes(c)))));
            refreshSelectOptions(machine,eligible.map(m=>
                new Option(m.name+' ('+m.id+')',m.id)));
            if(eligible.some(m=>m.id===oldMachine))machine.value=oldMachine;
            row.querySelector('button').disabled=rows.length<=2;
        }
        $('hub-resource-bundle-add').disabled=rows.length>=16;
        $('hub-resource-bundle-queue').disabled=rows.length<2||
            !rows.every(row=>row.querySelector('.hub-bundle-machine').value);
        const beesPanel=project==='bees_native';
        const container=$(beesPanel?'hub-bees-wan-bundles':'hub-resource-bundle-existing');
        const bundleMessage=beesPanel?'hub-bees-wan-bundle-message':'hub-resource-bundle-message';
        if(!container)return;
        container.replaceChildren();
        const groups=new Map();
        for(const job of state?.jobs||[]) {
            const id=job.resource_bundle?.id;
            if(!id)continue;
            if(!groups.has(id))groups.set(id,[]);
            groups.get(id).push(job);
        }
        // Keep unresolved bundles visible even after many completed runs.
        // Historical rows remain bounded; the complete job history is in Train.
        const newest=[...groups].reverse();
        const pending=newest.filter(([,members])=>members.some(job=>
            job.status!=='cancelled'&&!job.capacity_released_at));
        const completed=newest.filter(([,members])=>members.every(job=>
            job.status==='cancelled'||job.capacity_released_at));
        const visible=([,members])=>!beesPanel||members.some(j=>j.project_id==='bees_rollout');
        for(const [id,members] of [...pending,...completed].filter(visible).slice(0,32)) {
            members.sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index);
            const row=document.createElement('div');
            row.className='hub-pipeline-stage';
            const launchPlan=(state.bundle_start_plans||[])
                .filter(plan=>plan.bundle_id===id).at(-1);
            const unresolvedLaunch=launchPlan&&
                ['pending','needs_review'].includes(launchPlan.status);
            const active=members.filter(j=>j.status!=='cancelled');
            const claims=active.filter(j=>
                (state.reservations||[]).some(lease=>lease.id===j.lease_id&&
                    ['offered','acknowledged'].includes(lease.status)));
            const details=document.createElement('span');
            const lead=members[0];
            const label=beesPanel?(lead.run_name||lead.configuration_name)+' · revision '+lead.configuration_revision+' · ':'';
            details.textContent=label+'Bundle '+id.slice(-8)+' · '+
                members.length+' jobs · '+claims.length+' outstanding claims · '+
                members.map(j=>j.project_id+' on '+
                    (j.assigned_machine_id||'unassigned')+': '+j.status).join('; ')+
                (launchPlan?' · Scheduled launch '+launchPlan.status+
                    ' (expires '+new Date(launchPlan.expires_at).toLocaleString()+')'+
                    (launchPlan.status==='pending'&&launchPlan.waiting_reason
                        ?': '+launchPlan.waiting_reason
                        :launchPlan.reason?': '+launchPlan.reason:''):'');
            row.append(details);
            if(beesPanel) {
                const reasons=members.filter(job=>job.status==='waiting_adapter'&&
                    job.native_start_readiness?.eligible!==true).map(job=>
                    (job.assigned_machine_id||job.project_id)+': '+(job.pending_bees_bundle_start?'Start approved; ':'')+(job.native_start_readiness?.reason||'Awaiting native lease receipt'));
                if(reasons.length) {
                    const note=document.createElement('p');
                    note.className='muted';
                    note.textContent=reasons.join(' · ');
                    row.append(note);
                }
            }
            const complete=members.length===members[0].resource_bundle.size&&
                members.every((job,index)=>job.resource_bundle.index===index+1);
            const ids=members.map(job=>job.id);
            const elasticBees=members[0].project_id==='bees_native'&&
                members.slice(1).every(job=>job.project_id==='bees_rollout');
            const ready=members.filter(job=>job.status==='waiting_adapter'&&!job.dispatch_id&&
                job.native_start_readiness?.eligible===true);
            const learner=members[0];
            if(beesPanel&&complete&&elasticBees&&members.length>1)
                row.append(button('Duplicate WAN group',()=>duplicateBeesWanGroup(learner)));
            const canStart=complete&&!unresolvedLaunch&&(elasticBees
                ?['waiting_adapter','start_requested','launch_requested','running'].includes(learner.status)&&
                    members.some(job=>job.status==='waiting_adapter'&&!job.dispatch_id&&job.lease_id&&!job.pending_bees_bundle_start)
                :ready.length===members.length);
            const reserved=complete&&members.every(job=>
                job.status==='waiting_adapter'&&!job.dispatch_id&&
                Boolean(job.lease_id)&&Boolean(job.assigned_machine_id));
            if(reserved&&!unresolvedLaunch&&!elasticBees) {
                const usesGpu=members.some(job=>job.resources?.gpu_count>0);
                let keepAcrossRestart=false;
                if(!usesGpu) {
                    const label=document.createElement('label');
                    const check=document.createElement('input');
                    check.type='checkbox';
                    check.checked=false;
                    label.append(check,document.createTextNode(
                        ' Keep CPU-only approval across coordinator restart'));
                    label.title='Requires fresh authenticated agents, native preflight and the original matching resource claims. No ambiguous process is retried.';
                    row.append(label);
                    label.dataset.bundleRestart='1';
                    row.append(button('Schedule auto-start when ready',async()=>{
                        keepAcrossRestart=check.checked;
                        await scheduleLaunch(keepAcrossRestart,false);
                    }));
                }else {
                    row.append(button('Schedule GPU auto-start when ready',async()=>{
                        await scheduleLaunch(false,true);
                    }));
                }
                async function scheduleLaunch(restart,gpu) {
                    if(!confirm('Approve one native Start for each of the '+members.length+
                        ' reserved jobs as soon as ALL native lease receipts and Start checks pass? '+
                        'No work starts until every machine is qualified. '+
                        'Every finished/stopped member will release its own claim after a verified native report. '+
                        (gpu?'This includes GPU execution, expires after 20 minutes and NEVER survives a coordinator restart. ':
                            'This CPU-only approval expires after 24 hours. '+
                            (restart?'You explicitly authorize recovery after coordinator restart, only after fresh machine and lease reconciliation. ':
                                'It is disarmed on coordinator restart. '))+
                        'No failed, unverified or previously dispatched job is ever retried.'))return;
                    try{
                        const plan=await action('hub/resource-bundles/schedule-start',{
                            bundle_id:id,expected_job_ids:ids,confirm_schedule:true,
                            ...(gpu?{confirm_gpu_start:true}:{}),
                            ...(restart?{resume_after_restart:true,
                                confirm_restart_rearm:true}:{}),
                        });
                        feedback(bundleMessage,
                            plan.status==='authorized'
                                ?'All '+members.length+' bundle Starts authorized after verifying native readiness.'
                                :'Unattended bundle launch '+plan.status+'; waiting for fresh machine-local proof.');
                        await reload();
                    }catch(error){
                        feedback(bundleMessage,String(error.message||error));
                    }
                }
            }
            if(unresolvedLaunch)
                row.append(button('Cancel scheduled launch',async()=>{
                    if(!confirm('Cancel this unattended group Start approval? The reserved jobs and native claims remain unchanged.'))return;
                    try{
                        await action('hub/resource-bundles/cancel-start-plan',{
                            plan_id:launchPlan.id,confirm_cancel:true,
                        });
                        feedback(bundleMessage,
                            'Unattended Start permission revoked; reserved jobs remain unchanged.');
                        await reload();
                    }catch(error){
                        feedback(bundleMessage,String(error.message||error));
                    }
                }));
            if(canStart)row.append(button(elasticBees?'Start Bees bundle':'Start entire bundle',async()=>{
                const autoRelease=$('hub-native-release-on-terminal').checked;
                if(!confirm((elasticBees
                    ?'Start the previously reserved Bees bundle? Each assigned worker starts automatically. '
                    :'Authorize '+members.length+
                    ' independent native Starts across the selected Windows/Linux machines in one durable operation? '+
                    'All members must retain their original leases, fresh native readiness and any GPU access qualification. '+
                    'The machines enforce each Start independently; this does not guarantee simultaneous execution or link the jobs into distributed training. '+
                    'CUDA/ROCm GPU compute sharing is not an enforced quota. ')+
                    (autoRelease
                        ?'Verified native finished/stopped reports will release each member’s claimed capacity. '
                        :'Members keep their capacity claims after completion until released separately. ')))return;
                try{
                    const result=await action('hub/resource-bundles/start',{
                        bundle_id:id,expected_job_ids:ids,
                        confirm_start:true,release_on_terminal:autoRelease,
                    });
                    $('hub-native-release-on-terminal').checked=false;
                    feedback(bundleMessage,
                        'Authorized '+result.starts_authorized+
                        ' native Starts together. Each worker must still verify its own process.'+
                        (result.remaining_unstarted?' '+result.remaining_unstarted+
                            ' reserved Bees workers have pending Start approval and will dispatch when ready.':''));
                    await reload();
                }catch(error){
                    feedback(bundleMessage,String(error.message||error));
                }
            }));
            const canStop=complete&&members.some(job=>job.dispatch_id)&&
                members.some(job=>job.status!=='cancelled'&&!job.capacity_released_at);
            if(canStop)row.append(button('Stop / close bundle',async()=>{
                if(!confirm('Request native Stop for all active bundle members, including attached Bees actors, and cancel undelivered Starts? '+
                    'Finished/stopped members with verified native terminal receipts release their reservations. '+
                    'Running or offline members retain their resources until native Stop is verified. '+
                    'Failed or unverified owners may require manual reconciliation. '+
                    'Existing checkpoints, records and other experiments are untouched.'))return;
                try{
                    const result=await action('hub/resource-bundles/stop',{
                        bundle_id:id,expected_job_ids:ids,confirm_stop:true,
                    });
                    feedback(bundleMessage,
                        'Bundle shutdown: '+result.stops_requested+
                        ' Stop requests pending, '+result.cancelled+
                        ' unstarted members cancelled, '+result.released+
                        ' capacity claims released'+
                        (result.needs_review.length
                            ?'; '+result.needs_review.length+' members need review.':'.'));
                    await reload();
                }catch(error){
                    feedback(bundleMessage,String(error.message||error));
                }
            }));
            const canCancel=members.length===members[0].resource_bundle.size&&
                active.length>0&&active.every(j=>
                    j.status==='waiting_adapter'&&!j.dispatch_id);
            if(canCancel)row.append(button('Cancel all unstarted members',async()=>{
                if(!confirm('Cancel '+active.length+' unstarted bundle members and release their Hub claims? No native process will be stopped.'))return;
                try{
                    const result=await action('hub/resource-bundles/cancel',{
                        bundle_id:id,expected_job_ids:active.map(j=>j.id),
                        confirm_cancel:true,
                    });
                    feedback(bundleMessage,
                        'Cancelled '+result.cancelled_count+' unstarted members in bundle '+id.slice(-8)+'.');
                    await reload();
                }catch(error){
                    feedback(bundleMessage,String(error.message||error));
                }
            }));
            container.append(row);
        }
    }
    // Only a fresh, authenticated native report can distinguish a Stop
    // still awaiting delivery from a service already shutting down.
    function nativeJobLabel(job, fallback) {
        if(job.status==='start_requested'&&job.start_first_offered_at===null)
            return 'Start authorized; awaiting first worker delivery';
        if(job.status==='start_requested'&&job.automation_start_paused)
            return 'Automatic Start suspended; inspect or request Stop';
        const source=job.evaluation_stop_evidence?'Evaluation':
            job.stop_requested_at?'Operator':null;
        if(job.status==='stop_requested') {
            const prefix=source?source+' Stop':'Stop';
            return job.live_execution?.state==='stop_requested'
                ?prefix+' acknowledged; awaiting exit'
                :prefix+' requested; awaiting worker confirmation';
        }
        if(job.status==='unverified'&&source)
            return source+' Stop pending; native service state unverified';
        if(source&&['finished','failed','stopped'].includes(job.status))
            return fallback+' · '+source+' Stop was requested';
        return fallback;
    }
    function selectTab(next) {
        if (!['design','evaluations','train','monitor','compare','machines'].includes(next)) return;
        tab=next;
        saveView();
        for(const section of document.querySelectorAll('section[data-hub-tab]')) {
            const scope=section.dataset.project;
            const shouldHide=section.dataset.hubTab!==tab ||
                (scope==='bees' && project!=='bees') ||
                (scope==='other' && project==='bees');
            if(section.hidden!==shouldHide)section.hidden=shouldHide;
        }
        for(const b of document.querySelectorAll('[data-hub-go]')) {
            b.setAttribute('aria-selected',String(b.dataset.hubGo===tab));
        }
        $('bees-controls').hidden=project!=='bees' || !['train','monitor'].includes(tab);
        if(tab==='train'&&project==='bees') loadBeesControl();
        if(tab==='monitor'&&project==='bees') loadMonitorBees();
        if(tab==='compare')loadComparison();
        if(tab==='machines') loadLiveBeesWorkers();
    }
    const compareSlots=[];
    const rolloutRecommendations=document.createElement('div');
    rolloutRecommendations.id='hub-compare-rollout-recommendations';
    $('hub-compare-performance-diagnostics').append(rolloutRecommendations);
    const collectorStageProfiles=document.createElement('details');
    collectorStageProfiles.id='hub-compare-collector-stages';
    rolloutRecommendations.insertAdjacentElement('afterend',collectorStageProfiles);
    const secondsMetricsDetails=document.createElement('details');
    secondsMetricsDetails.id='hub-compare-recorded-seconds';
    collectorStageProfiles.insertAdjacentElement('afterend',secondsMetricsDetails);
     const globalChartMean=$('hub-compare-all-mean');
    const globalChartRolling=$('hub-compare-all-rolling');
    const globalChartSamples=$('hub-compare-all-samples');
    const globalCurriculumLabel=document.createElement('label');
    const globalCurriculum=document.createElement('input');
    globalCurriculum.type='checkbox';
    globalCurriculum.id='hub-compare-all-curriculum';
    globalCurriculumLabel.className='hub-plot-average-toggle';
    globalCurriculumLabel.title='Show recorded curriculum stage changes on all charts';
    globalCurriculumLabel.append(globalCurriculum,
        document.createTextNode(' Curriculum changes'));
    (globalChartRolling.closest('label')||globalChartRolling).after(globalCurriculumLabel);
    const comparisonRangeLabel=document.createElement('label');
    comparisonRangeLabel.className='hub-chart-range';
    const comparisonRange=document.createElement('select');
    comparisonRange.id='hub-compare-range';
    comparisonRange.title='Focus on the newest measured run and preceding context without changing cumulative step coordinates.';
    comparisonRange.append(new Option('Auto focus short runs','auto'),
        new Option('Full history','full'),new Option('Latest run + context','recent'));
    comparisonRangeLabel.append(document.createTextNode(' Chart range '),comparisonRange);
    globalCurriculumLabel.after(comparisonRangeLabel);
    function chartRangeMode() {
        return comparisonRanges.get(project)||(project==='bees_native'?'auto':'full');
    }
    comparisonRange.addEventListener('change',()=>{
        comparisonRanges.set(project,comparisonRange.value);
        saveView();
        refreshComparisonKeepingViewport();
    });
    function globalChartSettings() {
        if(!comparisonChartGlobalSettings.has(project))
            comparisonChartGlobalSettings.set(project,{
                mean:false,rolling:false,samples:50,
                curriculum:comparisonCurriculumDefaults.get(project)??true,
            });
        return comparisonChartGlobalSettings.get(project);
    }
    function syncGlobalChartControls() {
        comparisonRange.value=chartRangeMode();
        comparisonRange.disabled=$('hub-compare-x-axis').value!=='steps_completed';
        const settings=globalChartSettings();
        const charts=[...$('hub-compare-plots').children]
            .filter(element=>element.dataset.project===project)
            .map(element=>element._hubChart).filter(Boolean);
        globalChartMean.checked=settings.mean;
        globalChartMean.indeterminate=charts.some(chart=>
            chart.average.checked!==settings.mean);
        globalChartRolling.checked=settings.rolling;
        globalChartRolling.indeterminate=charts.some(chart=>
            chart.rolling.checked!==settings.rolling);
        globalCurriculum.checked=settings.curriculum;
        globalCurriculum.indeterminate=charts.some(chart=>
            chart.curriculum.checked!==settings.curriculum);
        const mixedSamples=charts.some(chart=>
            Number(chart.rollingSize.value)!==settings.samples);
        // Do not interrupt someone entering a window size during a refresh.
        if(document.activeElement!==globalChartSamples) {
            globalChartSamples.value=mixedSamples?'':String(settings.samples);
            globalChartSamples.placeholder=mixedSamples?'Mixed':'';
        }
    }
    function setGlobalChartSetting(setting,value) {
        const settings=globalChartSettings();
        settings[setting]=value;
        // A global choice resets older per-chart overrides, including
        // temporarily hidden charts, so newly selected plots inherit it.
        const overrides=setting==='mean'?comparisonChartAverages:
            setting==='rolling'?comparisonChartRolling:
            setting==='curriculum'?comparisonChartCurriculum:comparisonChartRollingSizes;
        for(const key of overrides.keys())
            if(key.startsWith(project+'|'))overrides.delete(key);
        for(const section of $('hub-compare-plots').children) {
            if(section.dataset.project!==project||!section._hubChart)continue;
            const chart=section._hubChart;
            if(setting==='mean')chart.average.checked=value;
            else if(setting==='rolling')chart.rolling.checked=value;
            else if(setting==='curriculum')chart.curriculum.checked=value;
            else chart.rollingSize.value=String(value);
            chart.signature=null;
        }
        if(setting==='curriculum')comparisonCurriculumDefaults.set(project,value);
        saveView();
        if(lastComparisonChart)
            drawComparisonCharts(lastComparisonChart.runs,
                lastComparisonChart.keys,lastComparisonChart.xKey);
        else syncGlobalChartControls();
    }
    globalCurriculum.addEventListener('change',()=>
        setGlobalChartSetting('curriculum',globalCurriculum.checked));
    globalChartMean.addEventListener('change',()=>
        setGlobalChartSetting('mean',globalChartMean.checked));
    globalChartRolling.addEventListener('change',()=>
        setGlobalChartSetting('rolling',globalChartRolling.checked));
    globalChartSamples.addEventListener('change',()=>{
        const requested=Number(globalChartSamples.value);
        const count=globalChartSamples.value.trim()&&Number.isFinite(requested)
            ?Math.min(256,Math.max(2,Math.trunc(requested)))
            :globalChartSettings().samples;
        globalChartSamples.value=String(count);
        setGlobalChartSetting('samples',count);
    });
    let lastComparisonChart=null,lastComparisonChartWidth=0;
     const chartSearchToolbar=document.createElement('div');
    chartSearchToolbar.className='hub-metric-toolbar';
    const chartSearch=document.createElement('input');
    chartSearch.id='hub-compare-chart-search';
    chartSearch.type='search';
    chartSearch.placeholder='Search selected charts by metric name or unit';
    chartSearch.setAttribute('aria-label','Search comparison charts');
    chartSearch.style.flex='1 1 240px';
    chartSearch.style.minWidth='0';
    const chartSearchClear=document.createElement('button');
    chartSearchClear.type='button';
    chartSearchClear.textContent='Clear';
    const chartSearchCount=document.createElement('span');
    chartSearchCount.setAttribute('role','status');
    chartSearchToolbar.append(chartSearch,chartSearchClear,chartSearchCount);
    $('hub-compare-plots').before(chartSearchToolbar);
    function updateChartSearch() {
        comparisonChartQueries.set(project,chartSearch.value);
        saveView();
        if(lastComparisonChart)
            drawComparisonCharts(lastComparisonChart.runs,
                lastComparisonChart.keys,lastComparisonChart.xKey);
    }
    chartSearch.addEventListener('input',updateChartSearch);
    chartSearchClear.addEventListener('click',()=>{
        chartSearch.value='';
        updateChartSearch();
        chartSearch.focus();
    });
    function chartSearchMatches(key,title,option,query) {
        const normalize=value=>String(value||'').toLowerCase().replace(/[_-]+/g,' ');
        const text=normalize([key.replace(/^metric:/,''),title,option?.textContent,
            option?.dataset.category,option?.dataset.displayName,option?.dataset.displayNote,option?.dataset.description].join(' '));
        return normalize(query).trim().split(/\s+/).every(term=>text.includes(term));
    }
    function updateChartSearchCount(visible,total) {
        chartSearchClear.disabled=!chartSearch.value;
        chartSearchCount.textContent=visible+' of '+total+' charts shown'+
            (total>0&&visible===0?' · No charts match this search.':'');
    }
    let compareSerial=0;
    const compareColor=i=>'hsl('+((i*137.508+211)%360).toFixed(2)+' 65% 38%)';
    function addComparisonSlot() {
        const slot='run'+(++compareSerial);
        compareSlots.push(slot);
        const row=document.createElement('div');
        row.className='hub-compare-run';
        const label=document.createElement('label');
        const select=document.createElement('select');
        select.id='hub-compare-'+slot;
        label.htmlFor=select.id;
        label.textContent='Run '+compareSerial;
        select.addEventListener('change',()=>{
            saveComparisonRuns();renderComparison();loadComparison();
        });
        const remove=button('Remove',()=>{
            compareSlots.splice(compareSlots.indexOf(slot),1);
            row.remove();
            saveComparisonRuns();
            renderComparison();
            loadComparison();
        });
        remove.title='Remove from comparison (does not modify the job)';
        const controls=document.createElement('div');
        controls.className='hub-compare-run-controls';
        controls.append(select,remove);
        row.append(label,controls);
        $('hub-compare-run-list').append(row);
        return slot;
    }
    function saveComparisonRuns() {
        const selected=compareSlots.map(slot=>$('hub-compare-'+slot)?.value||'');
        // Only explicit edits (or the first useful default) persist run
        // selections. A transient refresh is not an edit.
        savedCompareRuns.set(project,selected);
        saveView();
    }
    // Keep the native multi-select as the single source of selected IDs.
    // This searchable panel changes only its options, not the job/export API.
    function renderMetricPicker(selectId,pickerId) {
        const source=$(selectId),panel=$(pickerId);
        if(!source||!panel)return;
        if(!panel._metricView) {
            const toolbar=document.createElement('div');
            toolbar.className='hub-metric-toolbar';
            const search=document.createElement('input');
            search.type='search';
            search.placeholder='Search metric names or units';
            search.setAttribute('aria-label','Search metrics');
            const defaultsButton=document.createElement('button');
            if(defaultsButton) {
                defaultsButton.type='button';
                defaultsButton.textContent=selectId==='hub-job-metrics'
                    ?'Use project defaults':'Use saved run metrics';
                defaultsButton.addEventListener('click',()=>{
                    if(selectId==='hub-job-metrics') {
                        jobMetricChoicesByProject.delete(project);
                        saveView();
                        renderJobMetricSelection(true);
                    }else {
                        comparisonMetricOverrides.delete(project);
                        saveView();
                        renderComparison();
                    }
                });
            }
            const shownButton=document.createElement('button');
            shownButton.type='button';
            shownButton.textContent='Select shown';
            const clearButton=document.createElement('button');
            clearButton.type='button';
            clearButton.textContent='Clear selection';
            const count=document.createElement('span');
            count.className='hub-metric-count';
            count.setAttribute('aria-live','polite');
            const selectedSummary=document.createElement(
                selectId==='hub-compare-metric'?'details':'div');
            selectedSummary.className='hub-metric-selection-summary';
            selectedSummary.setAttribute('aria-label','Selected metrics');
            const selectedHeading=document.createElement(
                selectId==='hub-compare-metric'?'summary':'strong');
            selectedHeading.className='hub-metric-selected-heading';
            const selectedItems=document.createElement('div');
            selectedItems.className='hub-metric-selected-items';
            selectedSummary.append(selectedHeading,selectedItems);
            const rows=document.createElement('div');
            rows.className='hub-metric-options';
            rows.setAttribute('role','group');
            rows.setAttribute('aria-label','Available metrics');
            toolbar.append(search,...(defaultsButton?[defaultsButton]:[]),
                shownButton,clearButton,count);
            panel.append(toolbar,selectedSummary,rows);
            const matches=()=>[...source.options].filter(option=>
                (option.value+' '+option.textContent).toLowerCase()
                    .includes(search.value.trim().toLowerCase()));
            function draw(focusKey=null) {
                const scroll=rows.scrollTop;
                const visible=matches();
                const groups=new Map();
                for(const option of visible) {
                    const group=option.dataset.category||'Other metrics';
                    if(!groups.has(group))groups.set(group,[]);
                    groups.get(group).push(option);
                }
                const nodes=[];
                // Learning outcomes should not be buried below hundreds of
                // hardware/performance counters in the metric picker.
                const priority=group=>group.startsWith('Independent evaluation · ')?0:
                    group==='Learning outcomes'?1:group==='Performance and resources'?2:3;
                for(const [group,options] of [...groups].sort(([a],[b])=>
                    priority(a)-priority(b)||a.localeCompare(b))) {
                    // Operate on the complete category, even while a search
                    // shows only some of its members.
                    const categoryOptions=[...source.options].filter(option=>
                        (option.dataset.category||'Other metrics')===group);
                    const selectedCount=categoryOptions.filter(option=>option.selected).length;
                    const allSelected=selectedCount===categoryOptions.length;
                    const heading=document.createElement('button');
                    heading.type='button';
                    heading.className='hub-metric-group-title';
                    heading.setAttribute('aria-pressed',String(allSelected));
                    const actionText=allSelected?'Deselect all':'Select all';
                    heading.textContent=group+' · '+selectedCount+'/'+
                        categoryOptions.length+' selected · '+actionText+
                        (options.length!==categoryOptions.length
                            ?' ('+options.length+' shown)':'');
                    heading.setAttribute('aria-label',actionText+' metrics in '+group+
                        ' ('+selectedCount+' of '+categoryOptions.length+' selected)');
                    heading.title=allSelected?'Remove every metric in this category.'
                        :'Select every metric in this category.';
                    heading.addEventListener('click',()=>{
                        if(allSelected)for(const option of categoryOptions)option.selected=false;
                        else for(const option of categoryOptions)option.selected=true;
                        source.dispatchEvent(new Event('change',{bubbles:true}));
                        draw();
                    });
                    nodes.push(heading);
                    for(const option of [...options].sort((a,b)=>
                        Number(a.dataset.metricOrder??100)-Number(b.dataset.metricOrder??100)||
                        a.text.localeCompare(b.text))) {
                        const label=document.createElement('label');
                        label.className='hub-metric-choice';
                        const check=document.createElement('input');
                        check.type='checkbox';
                        check.checked=option.selected;
                        check.dataset.metricValue=option.value;
                        check.title=option.dataset.description||'';
                        label.title=check.title;
                        const key=option.value.replace(/^metric:/,'');
                        const name=document.createElement('span');
                        name.textContent=option.dataset.displayName||key;
                        const note=document.createElement('small');
                        note.textContent=option.dataset.displayNote??
                            option.textContent.slice(key.length).trim();
                        check.addEventListener('change',()=>{
                            option.selected=check.checked;
                            source.dispatchEvent(new Event('change',{bubbles:true}));
                            draw(option.value);
                        });
                        label.append(check,name,note);
                        nodes.push(label);
                    }
                }
                if(!visible.length) {
                    const empty=document.createElement('div');
                    empty.className='hub-metric-empty';
                    empty.textContent=source.options.length
                        ?'No metrics match this search.'
                        :'No metrics have been recorded for this project yet.';
                    nodes.push(empty);
                }
                rows.replaceChildren(...nodes);
                rows.scrollTop=scroll;
                const chosen=[...source.selectedOptions];
                selectedHeading.textContent='Selected metrics ('+chosen.length+')';
                selectedItems.replaceChildren(...(chosen.length?chosen.map(option=>{
                    const metric=option.dataset.chipName||option.value.replace(/^metric:/,'');
                    const remove=document.createElement('button');
                    remove.type='button';
                    remove.className='hub-metric-selected-chip';
                    remove.textContent=metric+' ×';
                    remove.setAttribute('aria-label','Remove '+metric+' from selected metrics');
                    remove.title=(option.dataset.description||'')+
                        '\nClick to remove '+metric;
                    remove.addEventListener('click',()=>{
                        option.selected=false;
                        source.dispatchEvent(new Event('change',{bubbles:true}));
                        draw();
                    });
                    return remove;
                }):[document.createTextNode('None selected')]));
                count.textContent=source.selectedOptions.length+
                    ' selected · '+visible.length+' of '+
                    source.options.length+' shown';
                if(focusKey!==null)
                    for(const check of rows.querySelectorAll('input[type="checkbox"]'))
                        if(check.dataset.metricValue===focusKey) {
                            check.focus({preventScroll:true});
                            break;
                        }
            }
            function toggle(checked,visibleOnly) {
                for(const option of visibleOnly?matches():[...source.options])
                    option.selected=checked;
                source.dispatchEvent(new Event('change',{bubbles:true}));
                draw();
            }
            search.addEventListener('input',()=>{rows.scrollTop=0;draw();});
            shownButton.addEventListener('click',()=>toggle(true,true));
            clearButton.addEventListener('click',()=>toggle(false,false));
            panel._metricView={search,draw,defaultsButton};
        }
        if(panel.dataset.metricProject!==project) {
            panel.dataset.metricProject=project;
            panel._metricView.search.value='';
        }
        panel._metricView.defaultsButton.hidden=selectId==='hub-compare-metric'&&project!=='bees_native';
        panel._metricView.draw();
        source.classList.add('is-enhanced');
    }
    function selectedComparisonMetrics() {
        return [...$('hub-compare-metric').selectedOptions].map(option=>option.value);
    }
    const chartAxes={
        steps_completed:{label:'Cumulative project steps'},
        elapsed_training_seconds:{label:'Reported elapsed training seconds'},
        active_training_time:{label:'Reported active training seconds'},
    };
    function comparisonRunIds(projectId) {
        return [...new Set((savedCompareRuns.get(projectId)||[]).filter(Boolean))].sort();
    }
    const comparisonHistoryFields=['samples','evaluations','evaluation_regressions',
        'evaluation_diagnostics','evaluation_open_diagnostics'];
    async function comparisonResponse(query) {
        const response=await fetch('/api/hub/progress?'+query,{cache:'no-store',
            signal:AbortSignal.timeout(60000)});
        const body=await response.json();
        if(!response.ok)throw Error(body.error||'Progress series unavailable');
        return body;
    }
    async function loadScopedComparison(requested,ids,prior,obsolete) {
        const selected=new Set(ids);
        const jobs=new Map(state.jobs.map(job=>[job.id,job]));
        // Do not let a large historical job prevent a new run from loading.
        // At most one response is in flight, and already loaded runs remain
        // visible if a different run fails or the selection changes.
        const ordered=[...ids].sort((a,b)=>
            String(jobs.get(b)?.created_at||'').localeCompare(String(jobs.get(a)?.created_at||'')));
        const result={...(prior||{}),project_id:requested,comparison_revisions:{}};
        for(const field of comparisonHistoryFields)
            result[field]=(prior?.[field]||[]).filter(row=>selected.has(row.job_id));
        for(const id of ids) {
            const token=prior?.comparison_revisions?.[id];
            if(token)result.comparison_revisions[id]=token;
        }
        const failures=[];
        let published=false;
        for(const id of ordered.length?ordered:[null]) {
            if(obsolete())return;
            const query=new URLSearchParams({project_id:requested,scope:'selected'});
            if(id!==null) {
                query.append('job_id',id);
                const token=result.comparison_revisions[id];
                if(token)query.append('known',id+':'+token);
            }
            try {
                const body=await comparisonResponse(query);
                if(obsolete())return;
                if(id!==null&&!body.comparison_unchanged?.includes(id)) {
                    for(const field of comparisonHistoryFields)
                        result[field]=[
                            ...result[field].filter(row=>row.job_id!==id),
                            ...(body[field]||[]).filter(row=>row.job_id===id),
                        ];
                }
                if(id!==null) {
                    delete result.comparison_revisions[id];
                    const revision=body.comparison_revisions?.[id];
                    if(revision)result.comparison_revisions[id]=revision;
                }
                for(const key of ['ephemeral','storage_warning','evaluation_storage_warning',
                    'max_tracked_jobs','max_samples_per_job'])
                    if(Object.hasOwn(body,key))result[key]=body[key];
            }catch(error) {
                if(obsolete())return;
                const reason=['AbortError','TimeoutError'].includes(error.name)
                    ?'request timed out':String(error.message||error);
                failures.push((id===null?'History':jobs.get(id)?hubJobLabel(jobs.get(id)):id.slice(0,8))+': '+reason);
                continue;
            }
            comparisonData={...result,comparison_revisions:{...result.comparison_revisions}};
            comparisonProject=requested;
            comparisonError=failures.length?failures.join('; '):null;
            // Paint the first successful response immediately. The regular
            // state poll can display subsequent results while the batch runs.
            if(!published&&tab==='compare')refreshComparisonKeepingViewport();
            published=true;
        }
        if(obsolete())return;
        comparisonData={...result,comparison_revisions:{...result.comparison_revisions}};
        comparisonProject=requested;
        comparisonError=failures.length?failures.join('; '):null;
    }
    async function loadComparison() {
        if(!state)return;
        const requested=project;
        const scoped=['bees_native','bees_rollout'].includes(requested);
        if(comparisonRequests.has(requested))return;
        if(scoped&&(selectionProject!==requested||!savedCompareRuns.has(requested)))
            refreshComparisonKeepingViewport();
        const ids=scoped?comparisonRunIds(requested):null;
        const selectionKey=JSON.stringify(ids);
        const prior=comparisonProject===requested?comparisonData:null;
        comparisonRequests.add(requested);
        const selectionChanged=()=>scoped&&
            JSON.stringify(comparisonRunIds(requested))!==selectionKey;
        const obsolete=()=>requested!==project||selectionChanged();
        try {
            if(scoped)await loadScopedComparison(requested,ids,prior,obsolete);
            else {
                const body=await comparisonResponse(new URLSearchParams({project_id:requested}));
                if(obsolete())return;
                comparisonData=body;
                comparisonProject=requested;
                comparisonError=null;
            }
            if(!obsolete()&&tab==='compare')refreshComparisonKeepingViewport();
        }catch(error){
            if(obsolete())return;
            if(comparisonProject!==requested)comparisonData=null;
            comparisonProject=requested;
            comparisonError=String(error.message||error);
            if(tab==='compare')refreshComparisonKeepingViewport();
        }finally{
            comparisonRequests.delete(requested);
            if(requested===project&&tab==='compare'&&selectionChanged())
                loadComparison();
        }
    }
    // Automatic comparison updates replace several panels and charts. Keep
    // the currently visible metric at the same viewport position rather than
    // allowing browser scroll anchoring to jump back to the first chart.
    function withCompareViewport(update) {
        const plots=$('hub-compare-plots');
        const sections=[...plots.querySelectorAll('.hub-progress-plot')];
        const visible=sections.find(section=>{
            const rect=section.getBoundingClientRect();
            return rect.bottom>0&&rect.top<window.innerHeight;
        });
        const anchorKey=visible?.dataset.metric;
        const anchorTop=visible?.getBoundingClientRect().top;
        const beforeScroll=window.scrollY;
        update();
        const replacement=anchorKey?[...plots.querySelectorAll('.hub-progress-plot')]
            .find(section=>section.dataset.metric===anchorKey):null;
        if(replacement&&Number.isFinite(anchorTop)) {
            window.scrollBy(0,replacement.getBoundingClientRect().top-anchorTop);
        }else if(window.scrollY!==beforeScroll)window.scrollTo(0,beforeScroll);
    }
    function refreshComparisonKeepingViewport() {
        withCompareViewport(renderComparison);
    }
    function comparisonAxisLabel(key) {
        return key==='steps_completed'&&project==='tinybrains'
            ?'Cumulative TinyBrains updates':chartAxes[key]?.label;
    }
    // Latest means newest created selected training job, never the first
    // comparison slot or most recently updated metrics. Exclude imported
    // evaluation-only audits, which have no native training diagnostics.
    function latestComparisonJob(jobs) {
        return jobs.filter(job=>!job.evaluation_history_only)
            .reduce((latest,job)=>!latest||
                Date.parse(job.created_at)>Date.parse(latest.created_at)?job:latest,null);
    }
    let completeJobExportActive=false;
    const runLogExportControls=new Map();
    function renderComparison() {
        if(!state)return;
        const jobs=project==='bees'?(state.bees?.runs||[]):
            [...state.jobs,...(state.historical_evaluation_jobs||[])]
                .filter(j=>j.project_id===project);
        const samples=comparisonProject===project&&comparisonData?.samples||[];
        const evalSamples=comparisonProject===project&&comparisonData?.evaluations||[];
        $('hub-compare-selection-panel').hidden=project==='bees';
        $('hub-historical-import').hidden=project!=='tinybrains';
        const history=new Map(samples.map(s=>[s.job_id,s.points||[]]));
        const evalHistory=new Map(evalSamples.map(s=>[s.job_id,s.points||[]]));
        const evalTotals=new Map(evalSamples.map(s=>
            [s.job_id,s.total_records??(s.points||[]).length]));
        const evalDiagnostics=new Map((comparisonProject===project
            ?comparisonData?.evaluation_diagnostics||[]:[])
            .map(s=>[s.job_id,s.events||[]]));
        const evalOpen=new Map((comparisonProject===project
            ?comparisonData?.evaluation_open_diagnostics||[]:[])
            .map(item=>[item.job_id,item]));
        const hasSamples=j=>j.live_execution?.progress||j.final_progress||
            history.get(j.id)?.length||evalHistory.get(j.id)?.length;
        const selectable=jobs.filter(j=>hasSamples(j)||hubComparisonEvaluation(j)||
            hubComparisonTerminal(j)||['waiting_adapter','waiting_predecessor',
                'start_requested','launch_requested','running','stop_requested']
                .includes(j.status)).reverse();
        const chartable=selectable.filter(hasSamples);
        const defaults=[...chartable,...selectable.filter(j=>!hasSamples(j))];
        const remembered=savedCompareRuns.get(project);
        const changedProject=selectionProject!==project;
        if(changedProject) {
            const count=remembered?.length??2;
            while(compareSlots.length>count) {
                const slot=compareSlots.pop();
                $('hub-compare-'+slot).closest('.hub-compare-run').remove();
            }
            while(compareSlots.length<count)addComparisonSlot();
        }
        selectionProject=project;
        const chooseDefaults=remembered===undefined&&defaults.length>0;
        const desiredRuns=remembered??(chooseDefaults?defaults.slice(0,2).map(j=>j.id):[]);
        const wanted=new Set(desiredRuns.filter(Boolean));
        // The progress archive can be unavailable during startup or refresh.
        // Keep previously chosen jobs selectable even without current samples.
        const options=[...selectable,...jobs.filter(j=>wanted.has(j.id)&&!selectable.some(row=>row.id===j.id))];
        for(let i=0;i<compareSlots.length;i++) {
            const select=$('hub-compare-'+compareSlots[i]);
            refreshSelectOptions(select,[
                new Option('No run',''),
                ...options.map(j=>new Option(
                    hubJobLabel(j)+
                    trialBatchLabel(j)+
                    ' · job '+(jobs.indexOf(j)+1)+
                    (j.evaluation_history_only
                        ?' · historical checkpoint audit'
                        :j.continuation_of_job_id
                            ?j.continuation_mode==='curriculum'
                                ?' · curriculum stage':' · continuation'
                            :' · initial run')+
                    ' · '+j.status+
                    ' · '+new Date(j.created_at).toLocaleDateString(),j.id)),
                ...[...wanted].filter(id=>!options.some(j=>j.id===id))
                    .map(id=>new Option('Run temporarily unavailable · '+id.slice(0,8),id))]);
            const desired=desiredRuns[i]||'';
            if([...select.options].some(option=>option.value===desired))select.value=desired;
        }
        if(chooseDefaults)saveComparisonRuns();
        const configs=(state.configurations||[]).filter(c=>c.active!==false&&c.project_id===project);
        const configSelect=$('hub-compare-selection-config'),previousConfig=configSelect.value;
        refreshSelectOptions(configSelect, [...configs.map(c=>
            new Option(c.name+' · revision '+c.revision,c.id))]);
        if(configs.some(c=>c.id===previousConfig))
            configSelect.value=previousConfig;
        const chosenIds=compareSlots.map(slot=>$('hub-compare-'+slot).value)
            .filter(Boolean);
        const candidateKey=JSON.stringify(chosenIds);
        if(candidateKey!==previewCandidateKey) {
            feedback('hub-compare-selection-ranking','');
            previewCandidateKey=candidateKey;
        }
        const readyForRanking=chosenIds.length>=2&&chosenIds.every(id=>{
            const candidate=jobs.find(j=>j.id===id);
            return candidate&&['finished','stopped'].includes(candidate.status)&&
                candidate.capacity_released_at;
        });
        $('hub-compare-selection-preview').disabled=!readyForRanking||
            new Set(chosenIds).size!==chosenIds.length||
            !['courier','tinybrains','bees_native'].includes(project);
        $('hub-compare-selection-queue').textContent=readyForRanking
            ?'Queue best evaluated continuation':'Schedule candidate selection';
        $('hub-compare-selection-queue').disabled=chosenIds.length<2||
            new Set(chosenIds).size!==chosenIds.length||!configs.length||
            !['courier','tinybrains','bees_native'].includes(project)||
            chosenIds.some(id=>jobs.find(j=>j.id===id)?.evaluation_history_only);
        const allPlans=(state.candidate_selections||[])
            .filter(p=>p.project_id===project);
        const plans=allPlans.slice(-5).reverse();
        const cancelSelect=$('hub-compare-selection-cancel-id');
        const oldPlan=cancelSelect.value;
        const cancellable=allPlans.filter(p=>
            ['waiting','needs_review'].includes(p.status)).reverse();
        refreshSelectOptions(cancelSelect, [...cancellable.map(p=>
            new Option(p.status+' · '+p.id.slice(-8),p.id))]);
        if(cancellable.some(p=>p.id===oldPlan))
            cancelSelect.value=oldPlan;
        $('hub-compare-selection-cancel').disabled=!cancellable.length;
        $('hub-compare-selection-review').disabled=!cancellable.some(p=>
            p.id===cancelSelect.value&&p.status==='needs_review');
        feedback('hub-compare-selection-status',plans.length
            ?plans.map(p=>(p.status==='queued'
                    ?'Queued winner '+p.winner_job_id?.slice(-8)+
                        ' · next job '+p.promoted_job_id?.slice(-8)
                    :p.status==='needs_review'
                        ?'Needs review: '+(p.error||'unresolved model identity')
                        :'Awaiting candidate completion or final checkpoint receipts: '+p.candidate_job_ids.length+
                            ' runs')+
                    ' · plan '+p.id.slice(-8)).join(' | ')
            :'No candidate selection scheduled.');
        const runs=compareSlots.map((slot,i)=>{
            const id=$('hub-compare-'+slot).value;
            const job=jobs.find(j=>j.id===id);
            return job?{job,color:compareColor(i),slot:String(i+1),
                points:history.get(id)||[],evaluation_points:evalHistory.get(id)||[],
                evaluation_suite_names:savedLocalEvaluationSuites,
                evaluation_total_records:evalTotals.get(id)??0,
                evaluation_diagnostics:evalDiagnostics.get(id)||[],
                evaluation_open_diagnostics:evalOpen.get(id)?.events||[],
                evaluation_open_count:evalOpen.get(id)?.total_open||0}:null;
        }).filter(Boolean);
        const metricSelect=$('hub-compare-metric');
        const oldMetrics=metricSelect.dataset.metricProject===project
            ?selectedComparisonMetrics():[];
        // Compare only what the selected runs actually published. Other
        // runs' metrics, saved requests and speculative capabilities are not data.
        const metricOptions=hubGenericMetricCatalog(runs).map(metric=>{
            const details=runs.flatMap(run=>run.evaluation_points||[]).find(row=>{
                const prefix=hubEvaluationMetricPrefix(row);
                return metric.key===prefix||metric.key.startsWith(prefix+'_');
            });
            const prefix=details?hubEvaluationMetricPrefix(details):null;
            const measurement=details?(metric.key===prefix
                ?'success rate':metric.key.slice(prefix.length+1).replace(/_/g,' ')):null;
            const identity=details?hubEvaluationMetricPresentation(runs,metric.key):null;
            return {key:'metric:'+metric.key,identity,
                label:details?(identity?.title||
                    'Evaluation '+details.suite_id+' · '+measurement)+
                    ' ('+(identity?.runtimeName||'Unverified evaluator')+')':
                    metric.key+' ('+metric.units.join('/')+')',
                units:metric.units};
        });
        // A selected metric may temporarily have no retained samples after a
        // restart. Keep its explicit selection visible and removable.
        const catalogKeys=new Set(metricOptions.map(item=>item.key));
        for(const key of comparisonMetricOverrides.get(project)||[])
            if(!catalogKeys.has(key))metricOptions.push({
                key,label:key.slice(7)+' (temporarily unavailable)',units:[],identity:null,
            });
        const priorMetricProject=metricSelect.dataset.metricProject;
        const metricOptionsChanged=refreshSelectOptions(metricSelect,
            metricOptions.map(m=>{
            const option=new Option(m.label,m.key);
            const key=m.key.slice(7);
            option.dataset.description=hubMetricDescription(key,m.units);
            option.title=option.dataset.description;
            if(m.identity) {
                const identity=m.identity;
                const runtime=identity.runtimeName;
                option.dataset.category='Independent evaluation · '+identity.suiteName;
                option.dataset.displayName=identity.metricName;
                option.dataset.displayNote=m.units.includes('ratio')?'Percent':
                    m.units.includes('count')?'Count':m.units.join(' / ');
                option.dataset.chipName=identity.title+' · '+runtime;
                const order=['Draw-adjusted score rate','Win rate','2-player draw-adjusted score rate',
                    '4-player draw-adjusted score rate','6-player draw-adjusted score rate',
                    'Mean finishing placement','Top-half finish rate','Wins','Draws','Losses'];
                const rank=order.indexOf(identity.metricName);
                option.dataset.metricOrder=String(rank<0?100:rank);
                option.dataset.description=(hubEvaluationMeasureDescription(identity.measure)||hubMetricDescription(key,m.units))+'\n'+identity.title+' · '+runtime+
                    (identity.runtimeShas.length>1
                        ?' · compare matching evaluator groups only.':'');
                option.title=option.dataset.description;
            }else option.dataset.category=metricCategory(key,'Other recorded metrics');
            return option;
        }));
        const keep=oldMetrics.filter(key=>metricOptions.some(m=>m.key===key));
        const preferred=[...new Set(runs.flatMap(run=>run.job.metric_selection||[]))]
            .map(key=>'metric:'+key)
            .filter(key=>metricOptions.some(m=>m.key===key));
        // On a new project view, show actual learning outcomes before the
        // alphabetically first resource counter. Explicit user choices win.
        // On first view choose one meaningful outcome per frozen evaluation
        // suite/runtime, not the first five alphabetically sorted counters
        // (which can all belong to Micro while Nano is never plotted).
        // Preserve explicit viewer selections and saved run preferences.
        const availableKeys=new Set(metricOptions.map(item=>item.key));
        // Only complete, reported metrics can be charted. A frozen Design
        // preference orders the series; it cannot invent measurements. Give
        // every frozen suite/runtime cohort its first curve before assigning
        // additional curves, so a multi-suite experiment remains visible.
        const evaluationPreferences=new Map();
        for(const run of runs)for(const receipt of run.evaluation_points||[]) {
            const prefix=hubEvaluationMetricPrefix(receipt);
            if(!evaluationPreferences.has(prefix))
                evaluationPreferences.set(prefix,new Set());
            // Only preferences for the suite actually attached to the run
            // apply. Imported audits without a policy still get score defaults.
            const policy=run.job.evaluation_monitor||run.job.evaluation_stop;
            const rules=policy?.all_of||[policy].filter(Boolean);
            if(rules.some(rule=>rule.suite_id===receipt.suite_id))
                for(const name of run.job.evaluation_monitor?.preferred_metrics||[])
                    evaluationPreferences.get(prefix).add(name);
        }
        const evaluationChoices=[...evaluationPreferences].sort(([a],[b])=>
            a.localeCompare(b)).map(([prefix,preferred])=>{
            const requested=[...preferred].map(name=>'metric:'+prefix+'_'+name)
                .filter(key=>availableKeys.has(key));
            const summary=[
                'metric:'+prefix+'_score_rate',
                'metric:'+prefix+'_survival_rate',
                'metric:'+prefix,
            ].find(key=>availableKeys.has(key));
            const multiplayerDefaults=prefix.startsWith('eval_tinybrains_')&&!requested.length
                ?['2p','4p','6p'].map(players=>'metric:'+prefix+'_score_rate_'+players)
                    .filter(key=>availableKeys.has(key)):[];
            return [...new Set([...(summary?[summary]:[]),...requested,...multiplayerDefaults])];
        });
        const learningDefaults=[
            'selection_candidate_survival_score',
            'selection_incumbent_survival_score','training_win_rate','training_score_rate',
            'training_mean_score','loss','entropy',
            'colony_window_deliveries','colony_window_feedings',
            'colony_window_births','colony_window_combat_deaths',
            'colony_mean_population',
            'ant_decisions_per_second'].map(name=>'metric:'+name)
            .filter(key=>availableKeys.has(key));
        const override=comparisonMetricOverrides.get(project);
        const matchingOverride=override?.filter(key=>availableKeys.has(key));
        const initial=project==='bees_native'
            ?(runs.some(run=>Array.isArray(run.job.metric_selection))?preferred:learningDefaults.slice(0,5))
            :keep.length?keep:preferred.length?preferred:learningDefaults.slice(0,5);
        const trainingAvailable=[...new Set([...preferred,...learningDefaults])]
            .filter(key=>!key.startsWith('metric:eval_'));
        const automatic=[...initial];
        if(!(project==='bees_native'&&runs.some(run=>Array.isArray(run.job.metric_selection)))&&
            !automatic.some(key=>!key.startsWith('metric:eval_')))
            automatic.unshift(...trainingAvailable.slice(0,5));
        // A manual selection (including an empty selection) is authoritative.
        // Evaluation recommendations belong only to automatic/default mode;
        // they must never be merged back into a saved viewer override.
        const metricChoices=[...new Set(override!==undefined
            ?matchingOverride:[...automatic,...evaluationChoices.flat()])]
            .filter(key=>availableKeys.has(key));
        for(const option of metricSelect.options)
            option.selected=metricChoices.includes(option.value);
        metricSelect.dataset.metricProject=project;
        if(metricOptionsChanged||priorMetricProject!==project||
            oldMetrics.join('\u0000')!==selectedComparisonMetrics().join('\u0000'))
            renderMetricPicker('hub-compare-metric','hub-compare-metric-picker');
        const selectedMetrics=selectedComparisonMetrics();
        const axisSelect=$('hub-compare-x-axis'),oldAxis=comparisonAxes.get(project)||'steps_completed';
        const timeAxes=['elapsed_training_seconds','active_training_time'];
        const availableTimeAxes=timeAxes.filter(key=>chartable.some(job=>
            hubComparisonPoints({job,points:history.get(job.id)||[]})
                .some(point=>hubComparisonAxisValue(point,key)!==null)));
        refreshSelectOptions(axisSelect, [
            new Option(comparisonAxisLabel('steps_completed'),'steps_completed'),
            ...availableTimeAxes.map(key=>new Option(comparisonAxisLabel(key),key))]);
        axisSelect.value=[...axisSelect.options].some(option=>
            option.value===oldAxis)?oldAxis:'steps_completed';
        const hasExportData=runs.some(run=>hubComparisonPoints(run).length);
        const legacyBeesCoordinator=project==='bees'&&
            !document.documentElement.dataset.hubDefaultProject;
        const completeExportUnavailable=completeJobExportActive||
            (project==='bees'&&!legacyBeesCoordinator);
        $('hub-compare-export-full').disabled=completeExportUnavailable||!runs.length;
        $('hub-compare-export-episodes').closest('label').hidden=
            !['bees_native','bees_rollout'].includes(project);
        const latest=latestComparisonJob(runs.map(run=>run.job));
        const latestButton=$('hub-compare-export-latest');
        latestButton.disabled=completeExportUnavailable||!latest;
        latestButton.title=latest?'Export only '+hubJobLabel(latest)+
            ' (newest selected run), without changing the comparison.':
            'Select a training run to export its complete diagnostics.';
        $('hub-compare-export-csv').disabled=!hasExportData||!selectedMetrics.length;
        $('hub-compare-export-json').disabled=!hasExportData&&!runs.some(run=>
            hubComparisonTerminal(run.job)||hubComparisonEvaluation(run.job));
        const note=comparisonError&&comparisonProject===project
            ?'Some comparison history is unavailable: '+comparisonError
            :comparisonProject!==project
                ?'Loading bounded, in-memory progress history...'
                :comparisonData?.storage_warning
                    ?comparisonData.storage_warning+' Live chart samples remain available; saved history may be incomplete.'
                    :comparisonData?.ephemeral
                        ?'Live chart samples are held in memory only. Final summaries remain available.'
                        :'Bounded chart history is saved separately from the training registry. For detailed investigation export the complete project-owned job history.';
        const freshness=runs.filter(run=>['running','stop_requested'].includes(run.job.status))
            .map(run=>{
                const latest=run.points.at(-1);
                if(!latest)return hubJobLabel(run.job)+': no chart samples yet.';
                const source=Date.parse(latest.source_modified_at);
                const live=run.job.live_execution?.progress;
                const lag=Number.isSafeInteger(live?.steps_completed)
                    ?Math.max(0,live.steps_completed-latest.steps_completed):null;
                return hubJobLabel(run.job)+': latest chart sample '+
                    (Number.isFinite(source)?new Date(source).toLocaleTimeString():'unknown')+
                    ' · '+latest.steps_completed.toLocaleString()+' steps'+
                    (lag>0?' · '+lag.toLocaleString()+' steps behind live progress':'')+'.';
            }).join(' ');
        feedback('hub-compare-notice',
            (state?.hub_observation_archive_issue
                ?state.hub_observation_archive_issue+' '
                :'')+(comparisonData?.evaluation_storage_warning||'')+' '+note+' '+freshness);
        const knownRoots=new Set(runs.map(r=>
            r.job.artifact_lineage_root_id||r.job.id));
        const warnings=[];
        const chartIdentityConflicts=hubEvaluationPrefixConflicts(runs);
        if(chartIdentityConflicts.size)
            warnings.push('Some evaluation chart series were withheld because frozen suite/runtime keys collide or the evaluator runtime is unverified in a multi-run comparison. They cannot be compared as identical controlled evaluations; original receipts remain in complete exports.');
        const regressionSignals=comparisonProject===project
            ?comparisonData?.evaluation_regressions||[]:[];
        for(const observation of regressionSignals) {
            const run=runs.find(run=>run.job.id===observation.job_id);
            if(!run)continue;
            if(observation.status==='regressed')
                warnings.push('Independent evaluation regression: Run '+run.slot+
                    ' suite '+observation.suite_id+' declined '+(100*observation.drop).toFixed(1)+
                    ' percentage points across '+observation.window_checkpoints+
                    '-checkpoint windows (early '+(100*observation.baseline.rate).toFixed(1)+
                    '%, latest '+(100*observation.latest.rate).toFixed(1)+
                    '%). This is an observational warning, not a Stop decision.');
            else if(observation.status==='inconclusive'||
                observation.status==='incompatible')
                warnings.push('Run '+run.slot+' suite '+observation.suite_id+
                    ' regression analysis '+observation.status+': '+observation.reason);
        }
        for(const run of runs) {
            const requested=run.job.evaluation_monitor?.preferred_metrics||[];
            if(requested.length&&run.evaluation_points.length) {
                const published=new Set(run.evaluation_points.flatMap(row=>
                    Object.keys(row.metrics||{})));
                const missing=requested.filter(name=>!published.has(name));
                if(missing.length)
                    warnings.push('Run '+run.slot+
                        ' requested independent evaluation chart measurements '+
                        missing.join(', ')+
                        ', but none appear in its current chart receipts'+
                        (run.evaluation_total_records>run.evaluation_points.length
                            ?' (history is sampled)':'')+
                        '. This is missing measurement evidence, not zero performance.');
            }
            if(run.evaluation_total_records>run.evaluation_points.length)
                warnings.push('Run '+run.slot+' displays '+
                    run.evaluation_points.length+' of '+
                    run.evaluation_total_records+
                    ' archived independent evaluation observations. The chart is sampled by frozen suite and runtime; Export complete job diagnostics to retrieve the original unsampled native-job history.');
            // All unresolved issues come from the complete immutable archive,
            // not the newest of the last 32 events or sampled chart receipts.
            for(const issue of run.evaluation_open_diagnostics) {
                warnings.push('Run '+run.slot+
                    (issue.evaluation_status==='failed'
                        ?' independent checkpoint '+issue.checkpoint_sha256+
                            ' evaluation failed for '+issue.suite_id+
                            (Number.isSafeInteger(issue.steps_completed)
                                ?' at update '+issue.steps_completed:'')+
                            ' ('+issue.attempted_at+'): '+issue.reason
                        :' has an unresolved independent evaluation receipt issue'+
                            (issue.suite_id?' for '+issue.suite_id:'')+
                            ' at '+issue.observed_at+': '+issue.issue)+
                    '. Missing evaluation evidence is not a model score; inspect evaluator health.');
            }
            if(run.evaluation_open_count>run.evaluation_open_diagnostics.length)
                warnings.push('Run '+run.slot+' has '+
                    (run.evaluation_open_count-run.evaluation_open_diagnostics.length)+
                    ' additional unresolved evaluator issues in the complete diagnostic archive.');
            const job=run.job;
            if(job.evaluation_history_only||!(job.evaluation_monitor||job.evaluation_stop)||
                !['running','stop_requested','stopped','finished','failed'].includes(job.status))
                continue;
            const machine=state.machines.find(item=>item.id===job.assigned_machine_id);
            if(machine?.status!=='connected')
                warnings.push('Run '+run.slot+' has no connected evaluator agent; missing results are not zero performance.');
            else {
                const services=(machine.evaluator_services||[])
                    .filter(item=>item.project===job.project_id);
                // Inactive unused schedules are not failures. Agent service
                // health is project-wide, not proof of a particular suite.
                const failed=services.filter(item=>
                    item.last_result==='failed'||item.service_state==='failed');
                for(const item of failed)
                    warnings.push('Evaluator service failure on '+(machine.name||machine.id)+
                        ': '+item.unit+(item.diagnostic?' ('+item.diagnostic+')':'')+
                        '. See Evaluations for service health; relevance to this run is unverified.');
                if(['running','stop_requested'].includes(job.status)&&
                    !services.some(item=>item.scheduler_state==='active'||
                        item.service_state==='running'))
                    warnings.push('Run '+run.slot+' has no confirmed active project evaluator scheduler'+
                        (machine.evaluator_service_issue
                            ?': '+machine.evaluator_service_issue:'')+
                        '; independent evaluation availability is unverified.');
            }
            if(!run.evaluation_points?.length)
                warnings.push('Run '+run.slot+' has no archived independent evaluation results. Training measurements are not substitutes for missing benchmark evidence.');
        }
        if(runs.some(run=>run.job.evaluation_history_only))
            warnings.push('Historical checkpoint audits are operator-imported, read-only observations. The Hub did not authorize or supervise their evaluation; verify the source report and frozen suite definitions. They cannot be promoted or resumed.');
        const definitions=new Map(),runtimes=new Map(),unidentifiedRuntimes=new Set();
        const suiteManifests=new Map();
        for(const run of runs)for(const row of run.evaluation_points||[]) {
            if(!definitions.has(row.suite_id))definitions.set(row.suite_id,new Set());
            definitions.get(row.suite_id).add(row.suite_sha256);
            // Compare immutable manifest field names only. The worker and
            // historical importer already verified each definition's hash;
            // never fabricate differences from guessed suite names.
            const archived=run.job.source_suites?.find(source=>
                source.suite_id===row.suite_id&&
                source.suite_sha256===row.suite_sha256);
            const canonical=row.suite_definition_canonical||archived?.definition;
            if(typeof canonical==='string')try {
                const manifest=JSON.parse(canonical);
                if(manifest&&typeof manifest==='object'&&!Array.isArray(manifest)) {
                    if(!suiteManifests.has(row.suite_id))
                        suiteManifests.set(row.suite_id,new Map());
                    suiteManifests.get(row.suite_id).set(row.suite_sha256,manifest);
                }
            }catch {}
            if(!runtimes.has(row.suite_id))runtimes.set(row.suite_id,new Set());
            if(/^[a-f0-9]{64}$/.test(row.runtime_sha256||''))
                runtimes.get(row.suite_id).add(row.runtime_sha256);
            else unidentifiedRuntimes.add(row.suite_id);
        }
        for(const [suite,digests] of definitions) {
            if(digests.size>1) {
                const manifests=[...(suiteManifests.get(suite)?.values()||[])];
                const changed=new Set();
                if(manifests.length>1) {
                    const fields=new Set(manifests.flatMap(Object.keys));
                    for(const name of fields) {
                        const baseline=JSON.stringify(manifests[0][name]);
                        if(manifests.slice(1).some(source=>
                            JSON.stringify(source[name])!==baseline))
                            changed.add(name);
                    }
                }
                warnings.push('Evaluation suite '+suite+
                    ' has different frozen definitions across these runs'+
                    (changed.size?'; differing verified fields: '+
                        [...changed].sort().slice(0,8).join(', ')+
                        (changed.size>8?' and '+(changed.size-8)+' more':'')
                        :' (not all full definitions were available for inspection)')+
                    '. Its curves are separate; do not combine them.');
            }
            if((runtimes.get(suite)?.size||0)>1)
                warnings.push('Evaluation suite '+suite+
                    ' used different evaluator runtimes. Only compare samples in the same evaluator group; the chart inspector checks the selected samples automatically.');
            if(runs.length>1&&unidentifiedRuntimes.has(suite))
                warnings.push('Evaluation suite '+suite+
                    ' has results without a verified evaluator runtime identity; cross-run runtime comparability is unproven.');
        }
        if(knownRoots.size<runs.length)
            warnings.push('Some selected jobs share checkpoint/artifact lineage, so they are not independent replicates.');
        if(runs.length>1) {
            const fingerprints=runs.map(r=>r.job.configuration_sha256);
            if(fingerprints.some(h=>typeof h!=='string'||h.length!==64))
                warnings.push('Frozen configuration fingerprints are unavailable for one or more runs.');
            else if(new Set(fingerprints).size>1) {
                // Show field names rather than JSON parameter values: enough
                // to explain a discrepancy without filling the chart with
                // long training configurations or experimental secrets.
                const configurations=runs.map(r=>r.job.frozen_parameters||{});
                const keys=[...new Set(configurations.flatMap(Object.keys))].sort();
                const different=keys.filter(key=>{
                    const first=JSON.stringify(configurations[0][key]);
                    return configurations.slice(1).some(c=>
                        JSON.stringify(c[key])!==first);
                });
                warnings.push('Different frozen configurations'+
                    (different.length?'; changed top-level fields: '+
                        different.slice(0,6).join(', ')+
                        (different.length>6?' and '+(different.length-6)+' more':''):'')+
                    '. Do not treat these as controlled replicates.');
            }else warnings.push('Frozen configurations match; this alone does not establish comparable evaluation cohorts or seeds.');
            const hostIds=runs.map(r=>r.job.assigned_machine_id).filter(Boolean);
            if(new Set(hostIds).size>1)
                warnings.push('Runs used different assigned machines; performance measurements may not be comparable.');
        }
        const selectedAxis=$('hub-compare-x-axis').value;
        const clockWithoutSamples=selectedAxis==='steps_completed'?[]:
            runs.filter(run=>!hubComparisonPoints(run).some(point=>
                hubComparisonAxisValue(point,selectedAxis)!==null));
        if(clockWithoutSamples.length)
            warnings.push('No recorded '+comparisonAxisLabel(selectedAxis)+
                ' for '+clockWithoutSamples.map(run=>
                    'Run '+run.slot+' ('+hubJobLabel(run.job)+')').join(', ')+
                '. These runs remain visible when using project updates.');
        const grouped=new Map();
        for(const warning of warnings) {
            const match=/^Run (\d+) (.+)$/.exec(warning);
            const message=match?match[2]:warning;
            if(!grouped.has(message))grouped.set(message,new Set());
            if(match)grouped.get(message).add(Number(match[1]));
        }
        const list=$('hub-compare-diagnostics-list');
        list.replaceChildren(...[...grouped].map(([message,slots])=>{
            const item=document.createElement('li');
            const numbers=[...slots].sort((a,b)=>a-b);
            let readable=message;
            for(const [id,suite] of savedLocalEvaluationSuites)
                readable=readable.replaceAll(id,suite.name);
            item.textContent=(numbers.length?
                (numbers.length===1?'Run ':'Runs ')+numbers.join(', ')+': ':'')+readable;
            return item;
        }));
        $('hub-compare-diagnostics').hidden=!grouped.size;
        $('hub-compare-diagnostics-heading').textContent='Comparison diagnostics ('+
            grouped.size+' distinct notice'+(grouped.size===1?'':'s')+')';
        feedback('hub-compare-chart-note',
            'Horizontal axis: '+(comparisonAxisLabel(selectedAxis)||chartAxes.steps_completed.label)+
            '. '+(selectedAxis==='elapsed_training_seconds'
                ?'Recorded trainer elapsed time; not the Hub heartbeat clock.'
                :selectedAxis==='active_training_time'
                    ?'Recorded active training time; pauses may be excluded.'
                    :'Project step counts, not wall-clock time.')+
            (clockWithoutSamples.length?' '+clockWithoutSamples.length+
                ' run(s) lack measurements for this axis.':'')+
            (selectedAxis==='steps_completed'&&chartRangeMode()!=='full'
                ?' Recent-run focus applies to training plots when appropriate. Select Full history to restore the entire range.':''));
        if(grouped.size) {
            const explanation=document.createElement('li');
            explanation.textContent='Source timestamps indicate when a trusted adapter published a summary. Charts are observational; no training decisions use chart data.';
            list.append(explanation);
        }
        const table=$('hub-compare-rows');
        table.replaceChildren();
        const headings=[...table.closest('table').querySelectorAll('thead th')];
        const labels=['Run','Status / host','Project steps','Selected metrics',
            'Reported metrics','Segment','Latest summary'];
        labels.forEach((label,i)=>{if(headings[i])headings[i].textContent=label;});
        for(const run of runs) {
            const j=run.job;
            const recorded=hubComparisonPoints(run);
            const latestTraining=j.live_execution?.progress||j.final_progress||null;
            const p=latestTraining||run.points.at(-1)||recorded.at(-1)||null;
            // The summary must show the last actually measured value for
            // each selected metric. Evaluation samples are checkpoint-bound,
            // so the latest training heartbeat cannot stand in for them.
            const observations=[...recorded,...(latestTraining?[latestTraining]:[])];
            const latestMetric=key=>{
                let found=null;
                for(const point of observations) {
                    const measurement=point.metrics?.[key.slice(7)];
                    if(!measurement||!Number.isFinite(measurement.value)||
                        !Number.isSafeInteger(point.steps_completed))continue;
                    if(!found||point.steps_completed>=found.point.steps_completed)
                        found={measurement,point};
                }
                return found;
            };
            const tr=document.createElement('tr');
            cell(tr,run.slot+' · '+hubJobLabel(j)+
                trialBatchLabel(j)+
                (j.continuation_of_job_id
                    ?j.continuation_mode==='curriculum'
                        ?' (curriculum stage)':' (continuation)'
                    :''));
            cell(tr,j.status+' · '+(j.assigned_machine_id||'unassigned')+
                (j.execution_diagnostic?' · '+j.execution_diagnostic:''));
            cell(tr,p?.steps_completed?.toLocaleString()||'—');
            const selectedSummary=selectedMetrics.map(key=>{
                const found=latestMetric(key);
                if(!found)return null;
                const {measurement,point}=found;
                const display=measurement.unit==='ratio'
                    ?(measurement.value*100).toLocaleString(undefined,{
                        maximumFractionDigits:2})+'%'
                    :measurement.value.toLocaleString(undefined,{
                        maximumFractionDigits:2})+
                        (measurement.unit==='count'?'':' '+measurement.unit);
                return key.slice(7)+': '+display+
                    (point.evaluation_identity
                        ?' (evaluated update '+point.steps_completed+')':'');
            }).filter(Boolean);
            const reportedMetrics=Object.keys(p?.metrics||{});
            const metricCell=(kind,items,separator)=>{
                const td=cell(tr,'');
                if(!items.length) {td.textContent='—';return;}
                const details=recordDetail('compare-metrics:'+kind+':'+j.id,
                    items.length+' '+kind+' metric'+(items.length===1?'':'s'),
                    items.join(separator));
                details.className='hub-compare-metric-details';
                td.append(details);
            };
            metricCell('selected',selectedSummary,' · ');
            metricCell('reported',reportedMetrics,', ');
            cell(tr,p?.segment_id||'—');
            cell(tr,p?.source_modified_at
                ?new Date(p.source_modified_at).toLocaleString():'—');
            table.append(tr);
        }
        if(!runs.length) {
            const tr=document.createElement('tr');
            cell(tr,selectable.length?'Select a run above to compare or export.':
                'No training samples, evaluation receipts or terminal jobs for this project.').colSpan=7;
            table.append(tr);
        }
        renderComparisonEvaluations(runs);
        renderScalingEvidence(runs,selectedMetrics);
        renderRolloutRecommendations(runs);
        renderCollectorStageProfiles(runs);
        renderMeasuredSeconds(runs);
        drawComparisonCharts(runs,selectedMetrics,
            $('hub-compare-x-axis').value);
    }
    function renderScalingEvidence(runs,keys) {
        const table=$('hub-compare-scaling-rows');
        table.replaceChildren();
        // Rates are the only sensible common unit for marginal throughput.
        // Time metrics, CPU/GPU busy percentages and losses are not throughput.
        const available=[...new Set(runs.flatMap(run=>
            hubComparisonPoints(run).flatMap(point=>
                Object.entries(point.metrics||{})
                    .filter(([,value])=>value.unit==='rate')
                    .map(([name])=>'metric:'+name))))];
        const key=keys.find(value=>available.includes(value))||null;
        const rows=hubScalingEvidence(runs,key,state?.jobs||[],
            state?.reservations||[]);
        feedback('hub-compare-scaling-summary',key
            ?'Median '+key.slice(7).replaceAll('_',' ')+' from recent recorded samples. CPU and GPU columns show allocations, not actual usage.'
            :'Select a recorded throughput metric to compare resource scaling.');
        feedback('hub-compare-scaling-note',key
            ?'Showing '+key.slice(7)+'. Medians use bounded chart samples from each run’s latest segment, not complete histories. '+
              'CPU/GPU values are allocations, not measured utilization. Distributed TinyBrains and Courier groups sum only their explicitly reserved learner and collector resources; the remote threads/CPU column shows frozen TinyBrains thread limits or Courier collector CPU leases, not actual CPU occupancy. Same-host Courier collectors are counted only with distinct, verified exclusive GPU leases. Marginal comparisons require five samples per job, completed jobs, verified matching resource leases, identical per-host RAM and shared GPU budgets, fixed machine group/configuration, physical GPU identity, and one increased CPU or GPU dimension. '+
              'They remain observational, not guaranteed improvements or independent learning evaluations.'
            :'Select a recorded throughput metric (unit: rate) above to inspect resource scaling. No CPU/GPU efficiency can be inferred from utilization alone.');
        for(const row of rows) {
            const tr=document.createElement('tr');
            cell(tr,row.slot+' · '+row.job_id.slice(-8));
            cell(tr,row.cpus===null?'Unknown':row.cpus.toLocaleString()+
                (row.distributed?' (group allocation)':''));
            cell(tr,row.gpus===null?'Unknown':row.gpus.toLocaleString());
            cell(tr,row.host||'Unknown');
            cell(tr,!row.distributed?'—':
                row.collector_threads===null
                    ?row.collector_cpus===null?'Unknown':'— / '+row.collector_cpus
                    :row.collector_threads+' / '+row.collector_cpus);
            cell(tr,String(row.sample_count));
            cell(tr,row.median_rate===null?'—':
                row.median_rate.toLocaleString(undefined,{maximumFractionDigits:2}));
            cell(tr,row.cpus&&row.median_rate!==null
                ?(row.median_rate/row.cpus).toLocaleString(undefined,{
                    maximumFractionDigits:2}):'—');
            const diff=row.comparison;
            cell(tr,diff
                ?'Compared with '+diff.baseline_slot+': '+
                    (diff.marginal_rate>=0?'+':'')+
                    diff.marginal_rate.toLocaleString(undefined,{
                        maximumFractionDigits:2})+
                    ' rate units per added '+diff.resource+
                    (diff.shared_lineage?' (same checkpoint lineage)':'')
                :'Not comparable');
            table.append(tr);
        }
        if(!rows.length) {
            const tr=document.createElement('tr');
            cell(tr,runs.length
                ?'No recorded rate samples for the selected runs and metric.'
                :'Select one or more runs to review observed scaling.').colSpan=9;
            table.append(tr);
        }
    }

    function renderCollectorStageProfiles(runs) {
        collectorStageProfiles.replaceChildren();
        const profiles=project==='tinybrains'
            ?runs.map(run=>({run,profile:hubCollectorStageProfile(run)}))
                .filter(item=>item.profile):[];
        collectorStageProfiles.hidden=!profiles.length;
        if(!profiles.length)return;
        const summary=document.createElement('summary');
        summary.textContent='Per-collector rollout stage timings ('+
            profiles.length+' run'+(profiles.length===1?'':'s')+')';
        collectorStageProfiles.append(summary);
        const format=value=>value===null?'—':
            value.toLocaleString(undefined,{maximumFractionDigits:2});
        for(const {run,profile} of profiles) {
            const heading=document.createElement('p');
            heading.textContent='Run '+run.slot+' · '+profile.job_id.slice(-8)+
                ' · '+profile.slots.length+'/'+profile.collector_count+
                ' collectors with at least five complete recent samples';
            collectorStageProfiles.append(heading);
            const table=document.createElement('table');
            const headers=['Collector','Samples','Decisions/s','Match steps/s',
                'Engine step/join (s)','Observation preparation (s)',
                'Inference (s)','Opponent processing (s)',
                'Model prepare (s)','Roundtrip (s)'];
            const tr=document.createElement('tr');
            for(const title of headers) {
                const th=document.createElement('th');
                th.textContent=title;
                tr.append(th);
            }
            const thead=document.createElement('thead');
            thead.append(tr);
            const tbody=document.createElement('tbody');
            for(const slot of profile.slots) {
                const row=document.createElement('tr');
                for(const value of [
                    slot.slot===0?'0 · learner':' '+slot.slot+' · remote',
                    String(slot.samples),format(slot.rate),format(slot.matchRate),
                    format(slot.engine),format(slot.observation),format(slot.inference),
                    format(slot.opponent),format(slot.model),
                    slot.slot===0?'—':format(slot.roundtrip),
                ])cell(row,value);
                tbody.append(row);
            }
            table.append(thead,tbody);
            collectorStageProfiles.append(table);
        }
        const note=document.createElement('p');
        note.textContent='Medians use up to 32 paired observations from the latest chart segment. Engine and inference timings are host-wall observations, not exclusive CPU or GPU time. When native steps are prefetched, the engine figure is remaining join wait and may overlap opponent preparation; full native batch wall is recorded separately. Remote roundtrip includes transfer and worker computation, not network latency alone. Missing columns are not inferred.';
        collectorStageProfiles.append(note);
    }
    function renderMeasuredSeconds(runs) {
        secondsMetricsDetails.replaceChildren();
        const profiles=runs.map(run=>({run,metrics:hubMeasuredSeconds(run)}))
            .filter(item=>item.metrics.length);
        secondsMetricsDetails.hidden=!profiles.length;
        if(!profiles.length)return;
        const heading=document.createElement('summary');
        heading.textContent='Recorded time metrics ('+profiles.length+
            ' run'+(profiles.length===1?'':'s')+', all projects)';
        secondsMetricsDetails.append(heading);
        const format=value=>value.toLocaleString(undefined,{
            maximumFractionDigits:4});
        for(const {run,metrics} of profiles) {
            const caption=document.createElement('p');
            caption.textContent='Run '+run.slot+' · '+run.job.id.slice(-8)+
                ' · top '+metrics.length+' metrics by recorded median';
            secondsMetricsDetails.append(caption);
            const table=document.createElement('table');
            const header=document.createElement('tr');
            for(const title of ['Metric','Samples','Median (s)',
                'Minimum (s)','Maximum (s)']) {
                const th=document.createElement('th');
                th.textContent=title;
                header.append(th);
            }
            const thead=document.createElement('thead');
            thead.append(header);
            const tbody=document.createElement('tbody');
            for(const metric of metrics) {
                const tr=document.createElement('tr');
                for(const item of [metric.key,String(metric.samples),
                    format(metric.median),format(metric.minimum),
                    format(metric.maximum)])cell(tr,item);
                tbody.append(tr);
            }
            table.append(thead,tbody);
            secondsMetricsDetails.append(table);
        }
        const note=document.createElement('p');
        note.textContent='Read-only medians from up to 64 observations in each run’s latest contiguous chart segment, with at least five samples per metric. Second- and millisecond-valued measurements are normalized to seconds. Known cumulative elapsed_training_seconds and active_training_time clocks are omitted from this ranking but remain chartable and exportable. Other duration metrics may be cumulative; overlapping stages cannot be added. These chart samples are not full-resolution profiling evidence. Export the histories for definitive bottleneck analysis.';
        secondsMetricsDetails.append(note);
    }
    function renderRolloutRecommendations(runs) {
        rolloutRecommendations.replaceChildren();
        const suggestions=project==='tinybrains'?runs.map(run=>({
            run,recommendation:hubRolloutWeightRecommendation(run),
        })).filter(item=>item.recommendation):[];
        rolloutRecommendations.hidden=!suggestions.length;
        if(!suggestions.length)return;
        const heading=document.createElement('strong');
        heading.textContent='Suggested rollout work distribution for next run';
        rolloutRecommendations.append(heading);
        for(const {run,recommendation:r} of suggestions) {
            const entry=document.createElement('p');
            const format=value=>value.toLocaleString(undefined,{maximumFractionDigits:1});
            entry.textContent='Run '+run.slot+' · '+r.job_id.slice(-8)+
                ' · '+r.samples+' paired updates · observed decisions/s ['+
                r.rates.map(format).join(', ')+'] · current weights ['+
                r.current.join(', ')+'] · proposed ['+r.weights.join(', ')+']. ';
            const action=button('Copy proposed weights to Train',()=>{
                distributedWeights.value=r.weights.join(',');
                selectTab('train');
                feedback('hub-job-message',
                    'Proposed weights copied to remote collector placement. Select the matching learner profile and collectors in the same order before queueing. No job was changed.');
            });
            entry.append(action);
            rolloutRecommendations.append(entry);
        }
        const disclaimer=document.createElement('p');
        disclaimer.textContent='Advisory starting estimates only: recent delivered rates depend on the previous work shares, network and workload. The suggested weights do not change CPU/GPU leases, optimize the live job, or certify higher PPO steps/s. Validate with a new fixed-allocation run.';
        rolloutRecommendations.append(disclaimer);
    }
    function renderComparisonEvaluations(runs) {
        const table=$('hub-compare-evaluation-rows');
        table.replaceChildren();
        const receipts=[];
        const suiteRows=[];
        const addConditions=(row,receipt)=>{
            const statusCell=cell(row,'Awaiting evaluation');
            if(receipt) {
                receipts.push(receipt);
                suiteRows.push({receipt,statusCell});
            }
        };
        const checkpoint=(row,receipt)=>{
            const update=receipt?.steps_completed;
            const target=cell(row,Number.isSafeInteger(update)?'Update '+update.toLocaleString():'—');
            if(receipt) {
                const inspector=document.createElement('details');
                const heading=document.createElement('summary');
                heading.textContent='Technical provenance';
                const body=document.createElement('pre');
                body.style.whiteSpace='pre-wrap';
                body.style.wordBreak='break-word';
                body.textContent=[
                    'Suite ID: '+receipt.suite_id,
                    'Frozen suite SHA-256: '+(receipt.suite_sha256||'unreported'),
                    'Checkpoint SHA-256: '+(receipt.checkpoint_sha256||'unreported'),
                    'Evaluator runtime SHA-256: '+(receipt.runtime_sha256||'unreported'),
                ].join('\n');
                inspector.append(heading,body);
                target.append(inspector);
            }
        };
        for(const run of runs) {
            const {job,slot,evaluation_points=[]}=run;
            if(job.evaluation_history_only) {
                const latest=new Map();
                for(const sample of evaluation_points) {
                    const previous=latest.get(sample.suite_id);
                    if(!previous||sample.steps_completed>previous.steps_completed)
                        latest.set(sample.suite_id,sample);
                }
                for(const receipt of latest.values()) {
                    const row=document.createElement('tr');
                    cell(row,slot+' · '+hubJobLabel(job)+' · historical audit');
                    cell(row,hubEvaluationSuiteDisplayName(runs,run,receipt));
                    addConditions(row,receipt);
                    cell(row,receipt.successes.toLocaleString()+' / '+receipt.trials.toLocaleString());
                    cell(row,(receipt.successes/receipt.trials).toLocaleString(
                        undefined,{style:'percent',maximumFractionDigits:2}));
                    checkpoint(row,receipt);
                    const detailsCell=cell(row,'');
                    const summary=document.createElement('details');
                    const heading=document.createElement('summary');
                    heading.textContent='Latest independent audit at update '+
                        receipt.steps_completed+' · inspect frozen definition';
                    const definition=job.source_suites?.find(item=>
                        item.suite_id===receipt.suite_id&&
                        item.suite_sha256===receipt.suite_sha256);
                    const body=document.createElement('pre');
                    body.textContent=definition?.definition||
                        'Frozen suite definition unavailable; use the original source report.';
                    const source=document.createElement('p');
                    source.textContent='Source report SHA-256: '+
                        (job.source_report_sha256||'unknown')+
                        ' · Operator-imported observation, not Hub native execution proof.';
                    summary.append(heading,source,body);
                    detailsCell.append(summary);
                    table.append(row);
                }
                continue;
            }
            const policy=job.evaluation_monitor||job.evaluation_stop;
            const rules=policy?.all_of||[policy].filter(Boolean);
            const passed=job.evaluation_stop_evidence?.all_of||null;
            const cohort=job.evaluation_candidates?.[0]?.receipts||{};
            const finalCohort=hubFinalEvaluationCohort(job);
            const entries=rules.length?rules:[null];
            for(const [index,rule] of entries.entries()) {
                // A bounded candidate cache is not a historical evaluator
                // archive. Prefer the newest *accepted* checkpoint receipt
                // for this exact suite, even after older candidates expire.
                // Never fill a missing suite with another suite's last result.
                const pinned=rule&&(rule.suite_sha256||
                    job.evaluation_suite_definitions?.[rule.suite_id]);
                const matches=receipt=>Boolean(receipt&&rule&&
                    receipt.suite_id===rule.suite_id&&
                    (!pinned||receipt.suite_sha256===pinned));
                const latestArchived=hubLatestEvaluatedReceipt(
                    job,rule,evaluation_points);
                const finalReceipt=rule&&finalCohort?.[rule.suite_id];
                const evidence=rule
                    ?[finalReceipt,latestArchived,passed?.[index],
                        cohort[rule.suite_id],
                        !policy?.all_of?job.evaluation_stop_evidence:null,
                        job.last_evaluation].find(matches)||null
                    :job.evaluation_stop_evidence||job.last_evaluation;
                const row=document.createElement('tr');
                cell(row,slot+' · '+job.configuration_name);
                cell(row,evidence?hubEvaluationSuiteDisplayName(runs,run,evidence):
                    rule?hubEvaluationSuiteName(run,rule.suite_id):'—');
                addConditions(row,evidence);
                cell(row,evidence?evidence.successes.toLocaleString()+' / '+
                    evidence.trials.toLocaleString():'—');
                cell(row,evidence?(evidence.successes/evidence.trials)
                    .toLocaleString(undefined,{style:'percent',maximumFractionDigits:2}):'—');
                checkpoint(row,evidence);
                const meets=Boolean(evidence&&rule&&!job.evaluation_monitor&&
                    evidence.trials>=rule.min_trials&&
                    evidence.successes/evidence.trials>=rule.min_success_rate);
                const final=Boolean(evidence&&evidence.checkpoint_sha256===job.checkpoint_model_sha256);
                const outcome=job.evaluation_monitor
                    ?evidence?(final?'Final checkpoint · monitoring result':
                        'Monitoring · evaluated checkpoint'):'Awaiting monitoring receipt'
                    :final?(meets?'Final checkpoint · suite target met':'Final checkpoint · below target'):
                        job.evaluation_stop_evidence?'All stop targets met':
                        evidence?(meets?'This suite passed; awaiting remaining gates':
                            'Target not met'):
                        rule?'Awaiting receipt':'No evaluation configured';
                cell(row,!final&&evidence&&job.checkpoint_model_sha256?'Earlier checkpoint · '+outcome:outcome);
                table.append(row);
            }
        }
        if(!runs.length) {
            const row=document.createElement('tr');
            cell(row,'Select runs to inspect their evaluation receipts.').colSpan=7;
            table.append(row);
        }
        const groups=new Map();
        for(const receipt of receipts) {
            if(!groups.has(receipt.suite_id))groups.set(receipt.suite_id,[]);
            groups.get(receipt.suite_id).push(receipt);
        }
        for(const {receipt,statusCell} of suiteRows) {
            const group=groups.get(receipt.suite_id);
            statusCell.textContent=hubEvaluationComparisonStatus(group);
        }
        feedback('hub-compare-evaluation-note',groups.size>1
            ?'Selected receipts use different suites. Compare rates only within matching evaluation conditions.'
            :'Statuses compare the displayed receipts, not every archived evaluation.');
    }
    function downloadChartBlob(blob,projectId,metricKey,extension) {
        const url=URL.createObjectURL(blob);
        const link=document.createElement('a');
        const slug=value=>String(value).replace(/[^a-zA-Z0-9_-]+/g,'-').slice(0,120);
        link.href=url;
        link.download=slug(projectId)+'-'+slug(metricKey.slice(7))+'-'+
            new Date().toISOString().replace(/[:.]/g,'-')+'.'+extension;
        document.body.append(link);
        try{link.click();}finally{
            link.remove();
            setTimeout(()=>URL.revokeObjectURL(url),1000);
        }
    }
    function exportSingleChartCsv(section) {
        const chart=section._hubChart;
        const snapshot=chart.svg._hubChartExport;
        if(!snapshot)throw Error('No visible recorded samples to export.');
        const fields=['project_id','metric','slot','job_id','run_name','configuration_name',
            'x_axis','x_value','steps_completed','source_modified_at','segment_id','break_before',
            'value','unit','numerator','denominator','sample_mean','rolling_mean','rolling_samples',
            'evaluation_suite_id','evaluation_suite_sha256','evaluation_runtime_sha256',
            'evaluation_checkpoint_sha256','evaluation_trials','evaluation_successes'];
        const rows=snapshot.rows();
        if(!rows.length)throw Error('No visible recorded samples to export.');
        const csv='\uFEFF'+fields.join(',')+'\r\n'+rows.map(row=>
            fields.map(key=>hubCsvCell(row[key])).join(',')).join('\r\n')+'\r\n';
        downloadChartBlob(new Blob([csv],{type:'text/csv;charset=utf-8'}),
            section.dataset.project,chart.key,'csv');
    }
    async function exportSingleChartPng(section) {
        const chart=section._hubChart,svg=chart.svg;
        const {width,height}=svg.viewBox.baseVal;
        if(!(width>0&&height>0))throw Error('No chart to export.');
        const title=section.querySelector('.hub-plot-header h3').textContent;
        const description=section.querySelector('.hub-plot-description').textContent;
        const entries=[...chart.legend.querySelectorAll('.hub-plot-legend-entry')]
            .filter(label=>label.querySelector('input')?.checked)
            .map(label=>({text:label.textContent.trim(),color:getComputedStyle(
                label.querySelector('.hub-plot-legend-swatch')).borderTopColor}));
        const clone=svg.cloneNode(true);
        // The SVG uses page CSS. Capture its actual computed appearance
        // before serializing it into a standalone raster image.
        const styleKeys=['fill','fill-opacity','stroke','stroke-width','stroke-opacity',
            'stroke-dasharray','stroke-dashoffset','stroke-linecap','stroke-linejoin',
            'opacity','font-family','font-size','font-weight','font-style',
            'text-anchor','dominant-baseline','paint-order','visibility','display'];
        const originals=[svg,...svg.querySelectorAll('*')];
        const copies=[clone,...clone.querySelectorAll('*')];
        for(let i=0;i<originals.length;i++) {
            const style=getComputedStyle(originals[i]);
            for(const key of styleKeys)
                copies[i].style.setProperty(key,style.getPropertyValue(key));
        }
        // Hover markers and the interactive inspector are not chart data.
        clone.querySelectorAll('.plot-hover-area,.plot-crosshair,[pointer-events="none"]')
            .forEach(element=>element.remove());
        clone.style.removeProperty('width');
        clone.style.removeProperty('height');
        clone.setAttribute('width',String(width));
        clone.setAttribute('height',String(height));
        const canvas=document.createElement('canvas');
        const ctx=canvas.getContext('2d');
        if(!ctx)throw Error('PNG export is unavailable in this browser.');
        const fontFamily=getComputedStyle(section).fontFamily||'sans-serif';
        const foreground=getComputedStyle(section.querySelector('h3')).color;
        let background='white';
        for(let element=section;element;element=element.parentElement) {
            const color=getComputedStyle(element).backgroundColor;
            if(color&&color!=='transparent'&&color!=='rgba(0, 0, 0, 0)') {
                background=color;break;
            }
        }
        const padding=16,contentWidth=width-2*padding;
        const wrap=(text,font,maxWidth)=>{
            ctx.font=font;
            const lines=[];
            let line='';
            for(const word of text.split(/\s+/).filter(Boolean)) {
                const candidate=line?line+' '+word:word;
                if(line&&ctx.measureText(candidate).width>maxWidth) {
                    lines.push(line);line=word;
                }else line=candidate;
                while(ctx.measureText(line).width>maxWidth&&line.length>1) {
                    let n=line.length-1;
                    while(n>1&&ctx.measureText(line.slice(0,n)).width>maxWidth)n--;
                    lines.push(line.slice(0,n));line=line.slice(n);
                }
            }
            if(line)lines.push(line);
            return lines;
        };
        const titleFont='bold 17px '+fontFamily,bodyFont='12px '+fontFamily;
        const legendFont='bold 12px '+fontFamily;
        const titleLines=wrap(title,titleFont,contentWidth);
        const descriptionLines=wrap(description,bodyFont,contentWidth);
        const legends=entries.map(entry=>({...entry,
            lines:wrap(entry.text,legendFont,contentWidth-30)}));
        const headerHeight=padding+titleLines.length*23+descriptionLines.length*17+8;
        const legendHeight=legends.reduce((sum,entry)=>sum+entry.lines.length*17+5,0);
        const totalHeight=headerHeight+height+legendHeight+padding*2;
        // Export at up to 2x resolution while bounding canvas allocation.
        const scale=Math.min(2,8192/width,8192/totalHeight,
            Math.sqrt(32_000_000/(width*totalHeight)));
        canvas.width=Math.max(1,Math.ceil(width*scale));
        canvas.height=Math.max(1,Math.ceil(totalHeight*scale));
        ctx.scale(scale,scale);
        ctx.fillStyle=background;
        ctx.fillRect(0,0,width,totalHeight);
        ctx.fillStyle=foreground;
        ctx.textBaseline='top';
        let top=padding;
        ctx.font=titleFont;
        for(const line of titleLines){ctx.fillText(line,padding,top);top+=23;}
        ctx.font=bodyFont;
        for(const line of descriptionLines){ctx.fillText(line,padding,top);top+=17;}
        const source=new Blob([new XMLSerializer().serializeToString(clone)],
            {type:'image/svg+xml;charset=utf-8'});
        const sourceUrl=URL.createObjectURL(source);
        try {
            const image=new Image();
            await new Promise((resolve,reject)=>{
                image.onload=resolve;
                image.onerror=()=>reject(Error('Could not rasterize the chart.'));
                image.src=sourceUrl;
            });
            ctx.drawImage(image,0,headerHeight,width,height);
        }finally{URL.revokeObjectURL(sourceUrl);}
        top=headerHeight+height+padding;
        ctx.font=legendFont;
        for(const entry of legends) {
            ctx.fillStyle=entry.color;
            ctx.fillRect(padding,top+5,20,4);
            ctx.fillStyle=foreground;
            for(const line of entry.lines){ctx.fillText(line,padding+30,top);top+=17;}
            top+=5;
        }
        const blob=await new Promise((resolve,reject)=>canvas.toBlob(value=>
            value?resolve(value):reject(Error('Could not encode the chart PNG.')),'image/png'));
        downloadChartBlob(blob,section.dataset.project,chart.key,'png');
    }
    function drawComparisonCharts(runs,keys,xKey) {
        const container=$('hub-compare-plots');
        lastComparisonChart={runs,keys,xKey};
        lastComparisonChartWidth=container.clientWidth;
        const query=comparisonChartQueries.get(project)||'';
        if(chartSearch.value!==query)chartSearch.value=query;
        if(!runs.length||!keys.length) {
            updateChartSearchCount(0,0);
            const notice=document.createElement('p');
            notice.className='hub-notice';
            notice.textContent=!runs.length
                ?'Select a run above to display recorded metric charts.'
                :$('hub-compare-metric').options.length
                    ?'No chart metrics are selected. Check one or more metrics above to display a graph.'
                    :'No recorded chart metrics are available for this project yet.';
            container.replaceChildren(notice);
            syncGlobalChartControls();
            return;
        }
        const existing=new Map([...container.children].filter(element=>
            element.classList.contains('hub-progress-plot')&&
            element.dataset.project===project&&element.dataset.metric)
            .map(element=>[element.dataset.metric,element]));
        const sections=keys.map(key=>{
            let section=existing.get(key);
            if(section)return section;
            section=document.createElement('div');
            section.className='hub-progress-plot';
            section.dataset.metric=key;
            section.dataset.project=project;
            const title=document.createElement('h3');
            title.textContent=key.slice(7).replaceAll('_',' ');
            const header=document.createElement('div');
            header.className='hub-plot-header';
            const toggles=document.createElement('div');
            toggles.className='hub-plot-toggles';
            const averageLabel=document.createElement('label');
            averageLabel.className='hub-plot-average-toggle';
            const throughput=key==='metric:environment_steps_per_second';
            averageLabel.title=throughput
                ?'Total completed steps divided by total elapsed seconds across retained intervals.'
                :'Mean of retained samples (weighted when additive sample counts are available).';
            const average=document.createElement('input');
            average.type='checkbox';
            const averageId=project+'|'+key;
            average.checked=comparisonChartAverages.get(averageId)??
                globalChartSettings().mean;
            averageLabel.append(average,document.createTextNode(throughput?' Show elapsed-time mean':' Show sample mean'));
            const rollingLabel=document.createElement('label');
            rollingLabel.className='hub-plot-average-toggle';
            rollingLabel.title=throughput
                ?'Steps divided by elapsed seconds across the latest N retained intervals, including zero-step intervals. Segment breaks restart the window.'
                :'Mean of up to N observations containing this metric. Other metrics may be reported between observations; explicit segment breaks and progress resets restart the window.';
            const rolling=document.createElement('input');
            rolling.type='checkbox';
            const rollingId=project+'|'+key;
            rolling.checked=comparisonChartRolling.get(rollingId)??
                globalChartSettings().rolling;
            rollingLabel.append(rolling,document.createTextNode(' Rolling mean'));
            const rollingSizeLabel=document.createElement('label');
            rollingSizeLabel.className='hub-plot-rolling-size-label';
            rollingSizeLabel.textContent=throughput?'Intervals':'Samples';
            const rollingSize=document.createElement('input');
            rollingSize.className='hub-plot-rolling-size';
            rollingSize.type='number';
            rollingSize.min='2';
            rollingSize.max='256';
            rollingSize.step='1';
            rollingSize.value=String(comparisonChartRollingSizes.get(rollingId)??
                globalChartSettings().samples);
            rollingSize.setAttribute('aria-label',
                'Rolling mean sample count for '+key.slice(7));
            rollingSize.title=throughput
                ?'Use the latest 2–256 retained time intervals. Older history may cover longer intervals because it is downsampled.'
                :'Use the latest 2–256 consecutive retained samples. Early windows use fewer samples; older history may cover more updates because it is downsampled.';
            rollingSizeLabel.append(rollingSize);
            const rollingControls=document.createElement('div');
            rollingControls.className='hub-plot-rolling-controls';
            rollingControls.append(rollingLabel,rollingSizeLabel);
            const csvButton=document.createElement('button');
            const pngButton=document.createElement('button');
            const exportMessage=document.createElement('small');
            exportMessage.setAttribute('role','status');
            for(const [button,format,exportChart] of [
                [csvButton,'CSV',exportSingleChartCsv],
                [pngButton,'PNG',exportSingleChartPng],
            ]) {
                button.type='button';
                button.textContent='Export '+format;
                button.title='Export this chart and its visible runs only';
                button.addEventListener('click',async()=>{
                    button.disabled=true;
                    exportMessage.textContent='';
                    try{await exportChart(section);}
                    catch(error){exportMessage.textContent=String(error.message||error);}
                    finally{button.disabled=false;}
                });
            }
            const curriculumLabel=document.createElement('label');
            curriculumLabel.className='hub-plot-average-toggle';
            curriculumLabel.title='Show curriculum changes at the first recorded sample of each new scheduled stage.';
            const curriculum=document.createElement('input');
            curriculum.type='checkbox';
            curriculum.checked=comparisonChartCurriculum.get(averageId)??
                globalChartSettings().curriculum;
            curriculumLabel.append(curriculum,document.createTextNode(' Curriculum changes'));
            toggles.append(averageLabel,rollingControls,curriculumLabel,csvButton,pngButton,exportMessage);
            header.append(title,toggles);
            const description=document.createElement('p');
            description.className='hub-plot-description';
            description.textContent=hubMetricDescription(key.slice(7));
            const svg=document.createElementNS('http://www.w3.org/2000/svg','svg');
            svg.setAttribute('role','img');
            svg.setAttribute('preserveAspectRatio','xMinYMin meet');
            svg.style.width='100%';
            svg.style.height='330px';
            const legend=document.createElement('div');
            legend.className='hub-plot-legend';
            const tooltip=document.createElement('div');
            tooltip.className='hub-plot-tooltip';
            tooltip.hidden=true;
            section.append(header,description,svg,tooltip,legend);
            const chart={key,runs,xKey,svg,legend,tooltip,average,rolling,curriculum,
                rollingSize,averageId,rollingId,signature:null,width:0};
            section._hubChart=chart;
            const redraw=()=>{
                chart.signature=null;
                drawComparisonChart(chart.runs,chart.key,chart.xKey,svg,
                    legend,tooltip,average.checked,rolling.checked,
                    Number(rollingSize.value),curriculum.checked);
            };
            curriculum.addEventListener('change',()=>{
                comparisonChartCurriculum.set(averageId,curriculum.checked);
                saveView();
                redraw();
                syncGlobalChartControls();
            });
            average.addEventListener('change',()=>{
                comparisonChartAverages.set(averageId,average.checked);
                saveView();
                redraw();
                syncGlobalChartControls();
            });
            rolling.addEventListener('change',()=>{
                comparisonChartRolling.set(rollingId,rolling.checked);
                saveView();
                redraw();
                syncGlobalChartControls();
            });
            rollingSize.addEventListener('change',()=>{
                const requested=Number(rollingSize.value);
                const count=Number.isFinite(requested)
                    ?Math.min(256,Math.max(2,Math.trunc(requested))):50;
                rollingSize.value=String(count);
                comparisonChartRollingSizes.set(rollingId,count);
                saveView();
                redraw();
                syncGlobalChartControls();
            });
            return section;
        });
        // Keep existing DOM nodes, event handlers and chart scroll/hover state
        // through the ten-second Hub heartbeat. Replace only if chart choices
        // or their order actually changed.
        if(sections.length!==container.children.length||
            sections.some((element,i)=>container.children[i]!==element))
            container.replaceChildren(...sections);
        const metricOptions=new Map([...$('hub-compare-metric').options].map(option=>[option.value,option]));
        let shown=0;
        for(const section of sections) {
            const chart=section._hubChart;
            chart.runs=runs;chart.xKey=xKey;
            const metricKey=chart.key.slice(7);
            const identity=hubEvaluationMetricPresentation(runs,metricKey);
            const title=identity?.title||metricKey.replaceAll('_',' ');
            const matches=chartSearchMatches(chart.key,title,metricOptions.get(chart.key),query);
            section.hidden=!matches;
            // Explicit display override also works with plot styles that set display.
            section.style.display=matches?'':'none';
            if(!matches)continue;
            shown++;
            const mixed=Boolean(identity&&identity.runtimeShas.length>1);
            for(const control of [chart.average,chart.rolling,chart.rollingSize]) {
                control.disabled=mixed;
                control.title=mixed?'Statistical overlays are disabled across different evaluator runtimes.':'';
            }
            section.querySelector('.hub-plot-header h3').textContent=
                identity?.title||metricKey.replaceAll('_',' ');
            section.querySelector('.hub-plot-description').textContent=
                (identity?hubEvaluationMeasureDescription(identity.measure)||hubMetricDescription(metricKey):hubMetricDescription(metricKey))+
                (identity?' '+hubEvaluationMetricSummary(runs,metricKey,identity):'');
            const signature=JSON.stringify({
                project,xKey,metricKey,range:chartRangeMode(),
                runs:runs.map(run=>({
                    id:run.job.id,label:hubJobLabel(run.job),
                    slot:run.slot,color:run.color,
                    points:hubComparisonPoints(run).map(p=>({
                        source:p.source_modified_at,segment:p.segment_id,
                        breakBefore:p.break_before,steps:p.steps_completed,
                        axis:hubComparisonAxisValue(p,xKey),
                        measurement:p.metrics?.[metricKey]||null,
                        weight:p.metric_weights?.[metricKey]||null,
                        evaluation:p.evaluation_identity||null,
                        curriculumStage:p.metrics?.curriculum_stage?.value??null,
                    })),
                })),
            });
            const width=Math.round(chart.svg.getBoundingClientRect().width||
                chart.svg.clientWidth||900);
            if(chart.signature===signature&&chart.width===width)continue;
            drawComparisonChart(runs,chart.key,xKey,chart.svg,chart.legend,
                chart.tooltip,chart.average.checked,chart.rolling.checked,
                Number(chart.rollingSize.value),chart.curriculum.checked);
            chart.signature=signature;chart.width=width;
        }
        updateChartSearchCount(shown,sections.length);
        syncGlobalChartControls();
    }
    function drawComparisonChart(runs,key,xKey,svg,legend,tooltip,showAverage,showRolling,rollingSamples=50,showCurriculum=true) {
        rollingSamples=Number.isSafeInteger(rollingSamples)
            ?Math.min(256,Math.max(2,rollingSamples)):50;
        const width=Math.max(320,Math.round(svg.getBoundingClientRect().width||
            svg.clientWidth||svg.parentElement?.clientWidth||900));
        svg.setAttribute('viewBox','0 0 '+width+' 330');
        legend.replaceChildren();
        const wasPinned=tooltip.dataset.pinned==='true';
        const previousScroll=tooltip.scrollTop;
        if(!wasPinned)tooltip.hidden=true;
        svg.onpointermove=null;
        svg.onpointerleave=null;
        let axisLabel=comparisonAxisLabel(xKey);
        const genericKey=key.startsWith('metric:')?key.slice(7):null;
        const displayIdentity=genericKey?hubEvaluationMetricPresentation(runs,genericKey):null;
        // Independent evaluations are checkpoint observations, not trainer
        // telemetry. Dashed guides may connect observed points, but must
        // never manufacture samples or suggest games ran between them.
        const discreteEvaluation=Boolean(genericKey)&&runs.some(run=>
            (run.evaluation_points||[]).some(row=>{
                const prefix=hubEvaluationMetricPrefix(row);
                return genericKey===prefix||genericKey.startsWith(prefix+'_');
            }));
        const mixedRuntimes=Boolean(discreteEvaluation&&displayIdentity?.runtimeShas.length>1);
        const mixedDefinitions=Boolean(discreteEvaluation&&displayIdentity?.suiteShas?.length>1);
        if(mixedRuntimes||mixedDefinitions) {showAverage=false;showRolling=false;}
        const runtimeIndex=point=>displayIdentity?.runtimeShas.indexOf(
            point.evaluation_identity?.runtime_sha256||null)??0;
        const units=genericKey?[...new Set(runs.flatMap(run=>
            hubComparisonPoints(run).map(point=>
                point.metrics?.[genericKey]?.unit).filter(Boolean)))]:[];
        const metric=genericKey?{
            label:(displayIdentity?.title||genericKey)+' ('+(units.join('/')||'unknown')+')',
            rate:units.length===1&&units[0]==='ratio',
        }:null;
        svg.replaceChildren();
        svg._hubChartExport=null;
        if(!metric||!axisLabel)return;
        const ns='http://www.w3.org/2000/svg';
        const node=(tag,attrs={},content=null)=>{
            const item=document.createElementNS(ns,tag);
            for(const [name,value] of Object.entries(attrs))
                item.setAttribute(name,String(value));
            if(content!=null)item.textContent=String(content);
            svg.append(item);
            return item;
        };
        if(units.length>1) {
            node('text',{x:width/2,y:160,'text-anchor':'middle'},
                'Selected metric uses incompatible units across runs');
            return;
        }
        svg.setAttribute('aria-label',metric.label+
            ' by '+axisLabel.toLowerCase()+' for selected runs'+
            (discreteEvaluation
                ?'; dashed guides connect only measured checkpoints; gaps are not evaluations':''));
        const allSeries=runs.map(run=>({
            ...run,valid:hubComparisonPoints(run),
        }));
        // A Bees interval ratio/mean is a quotient of additive observations.
        // Never give a tiny interval the same weight as thousands of games.
        const throughput=genericKey==='environment_steps_per_second'&&!discreteEvaluation;
        const throughputWeights=new Map();
        if(throughput)for(const run of allSeries)
            for(const [point,weight] of hubThroughputWeights(run.valid))
                throughputWeights.set(point,weight);
        const weightedSample=point=>throughput
            ?throughputWeights.get(point)||null
            :point.metric_weights?.[genericKey]||null;
        const pointValue=point=>{
            if(!throughput)return hubMetricValue(point,key);
            const weight=weightedSample(point);
            return weight?weight.numerator/weight.denominator:null;
        };
        const usable=p=>hubComparisonAxisValue(p,xKey)!==null&&
            Number.isFinite(pointValue(p))&&
            (!discreteEvaluation||Boolean(p.evaluation_identity));
        const weighted=throughput||allSeries.some(run=>run.valid.some(point=>weightedSample(point)));
        const meanFor=points=>{
            const valid=points.filter(usable);
            if(weighted) {
                const pairs=valid.map(weightedSample).filter(v=>v&&v.denominator>0);
                if(!pairs.length||pairs.length!==valid.length)return null;
                return pairs.reduce((sum,v)=>sum+v.numerator,0)/pairs.reduce((sum,v)=>sum+v.denominator,0);
            }
            return valid.length?valid.reduce((sum,p)=>sum+pointValue(p),0)/valid.length:null;
        };
        const visible=run=>comparisonChartRunVisibility.get(
            project+'|'+key+'|'+run.job.id)!==false;
        const series=allSeries.filter(visible);
        const focus=xKey==='steps_completed'&&!discreteEvaluation
            ?hubComparisonRecentRange(series,usable,chartRangeMode()):null;
        if(focus) {
            // Compute interval weights on the complete source history first.
            // Draw and export only the retained real observations in view.
            for(const run of allSeries)
                run.valid=run.valid.filter(point=>{
                    const step=hubComparisonAxisValue(point,xKey);
                    return step!==null&&step>=focus.min&&step<=focus.max;
                });
            axisLabel+=' (recent run + context)';
            svg.setAttribute('aria-label',metric.label+' by '+axisLabel.toLowerCase());
        }
        for(const run of allSeries) {
            const checkbox=document.createElement('input');
            checkbox.type='checkbox';
            checkbox.checked=visible(run);
            checkbox.setAttribute('aria-label',
                'Show '+hubJobLabel(run.job)+' in '+(displayIdentity?.title||genericKey)+' chart');
            checkbox.title='Show or hide this run in this chart';
            const legendItem=document.createElement('label');
            legendItem.className='hub-plot-legend-entry';
            const swatch=document.createElement('span');
            swatch.className='hub-plot-legend-swatch';
            swatch.style.borderColor=run.color;
            const unit=units[0]||'';
            const samples=run.valid.filter(usable).map(p=>pointValue(p));
            const mean=meanFor(run.valid);
            const formatted=value=>unit==='ratio'
                ?(value*100).toFixed(2)+'%'
                :Number(value).toLocaleString(undefined,{maximumFractionDigits:2})+
                    (unit==='seconds'?' s':unit==='rate'?' /s':
                        unit==='mb'?' MiB':unit==='watts'?' W':
                        unit==='scalar'||unit==='count'?'':' '+unit);
            legendItem.append(checkbox,swatch,document.createTextNode(
                run.slot+' · '+hubJobLabel(run.job)+
                (discreteEvaluation?' · '+samples.length+' evaluations'+
                    (mixedRuntimes&&samples.length?' · '+[...new Set(run.valid.filter(usable)
                        .map(point=>hubEvaluationRuntimeLabel(displayIdentity.runtimeShas,
                            point.evaluation_identity?.runtime_sha256)))].join(', '):''):'')+
                (showAverage&&mean!==null?' · mean '+formatted(mean):'')+
                (showRolling?' · '+(throughput?'elapsed-time-weighted ':weighted?'sample-weighted ':'')+'rolling up to '+rollingSamples+' intervals':'')));
            checkbox.addEventListener('change',()=>{
                const visibilityKey=project+'|'+key+'|'+run.job.id;
                if(checkbox.checked)comparisonChartRunVisibility.delete(visibilityKey);
                else comparisonChartRunVisibility.set(visibilityKey,false);
                saveView();
                delete tooltip.dataset.pinned;
                delete tooltip.dataset.pinnedFraction;
                tooltip.classList.remove('hub-plot-tooltip-pinned');
                drawComparisonChart(runs,key,xKey,svg,legend,tooltip,
                    showAverage,showRolling,rollingSamples,showCurriculum);
            });
            legend.append(legendItem);
        }
        const values=series.flatMap(r=>r.valid
            .filter(usable)
            .map(p=>({x:hubComparisonAxisValue(p,xKey),y:pointValue(p)})));
        if(!values.length) {
            node('text',{x:width/2,y:160,'text-anchor':'middle'},
                series.length
                    ?'No recorded samples for the selected runs and metric'
                    :'All runs hidden. Check a run in the legend to display it.');
            return;
        }
        const bounds={left:85,right:width-24,top:20,bottom:270};
        let xmin=Infinity,xmax=-Infinity,minY=0,maxY=0;
        for(const point of values) {
            xmin=Math.min(xmin,point.x);xmax=Math.max(xmax,point.x);
            minY=Math.min(minY,point.y);maxY=Math.max(maxY,point.y);
        }
        const countMetric=units.length===1&&units[0]==='count';
        const ymin=metric.rate?0:countMetric?0:minY*1.05;
        // An all-zero count is still an integer count, not 0.001 of a game.
        const ymax=metric.rate?1:countMetric
            ?Math.max(4,Math.ceil(maxY*1.05/4)*4)
            :maxY>0?maxY*1.05:1;
        const oneCoordinate=xmin===xmax;
        const x=v=>oneCoordinate?(bounds.left+bounds.right)/2:
            bounds.left+(v-xmin)/Math.max(1,xmax-xmin)*
                (bounds.right-bounds.left);
        const y=v=>bounds.bottom-(v-ymin)/Math.max(1e-9,ymax-ymin)*
            (bounds.bottom-bounds.top);
        for(let i=0;i<=4;i++) {
            const value=ymin+(ymax-ymin)*i/4,yp=y(value);
            node('line',{x1:bounds.left,y1:yp,x2:bounds.right,y2:yp,
                class:'plot-grid'});
            node('text',{x:75,y:yp+4,'text-anchor':'end'},
                metric.rate?(value*100).toFixed(0)+'%':
                    Number(value.toPrecision(3)).toLocaleString());
        }
        if(oneCoordinate) {
            node('text',{x:x(xmin),y:295,'text-anchor':'middle'},
                Math.round(xmin).toLocaleString());
            if(discreteEvaluation)
                node('text',{x:width/2,y:55,'text-anchor':'middle'},
                    'One evaluated checkpoint update — no trend yet');
        }else for(let i=0;i<=4;i++) {
            const value=xmin+(xmax-xmin)*i/4,xp=x(value);
            node('text',{x:xp,y:295,'text-anchor':i===0?'start':i===4?'end':'middle'},
                Math.round(value).toLocaleString());
        }
        node('line',{x1:bounds.left,y1:bounds.bottom,
            x2:bounds.right,y2:bounds.bottom,class:'plot-axis'});
        node('line',{x1:bounds.left,y1:bounds.top,
            x2:bounds.left,y2:bounds.bottom,class:'plot-axis'});
        node('text',{x:width/2,y:320,'text-anchor':'middle'},
            axisLabel);
        if(showCurriculum) {
            const markers=[];
            const addTitle=(element,description)=>{
                const title=document.createElementNS(ns,'title');
                title.textContent=description;
                element.append(title);
            };
            for(const run of series) {
                for(const change of hubComparisonCurriculumChanges(run.valid,xKey,true)) {
                    const {stage,coordinate}=change;
                    if(coordinate<xmin||coordinate>xmax)continue;
                    const xp=x(coordinate);
                    const line=node('line',{x1:xp,x2:xp,
                        y1:bounds.top,y2:bounds.bottom,stroke:run.color,
                        'stroke-width':1,'stroke-opacity':0.35,'stroke-dasharray':'4 5',
                        class:'plot-curriculum-change'});
                    const description=hubCurriculumMarkerDescription(run.job,change);
                    addTitle(line,description);
                    markers.push({xp,stage,description});
                }
            }
            // Dense or coincident transitions share a readable label, retaining
            // each run's stage details rather than obscuring overlapping text.
            const groups=[];
            for(const marker of markers.sort((a,b)=>a.xp-b.xp)) {
                const last=groups[groups.length-1];
                if(last&&marker.xp-last[0].xp<20)last.push(marker);
                else groups.push([marker]);
            }
            for(const group of groups) {
                const numbers=[...new Set(group.map(marker=>marker.stage))];
                const label=numbers.length<=2?numbers.join(','):numbers[0]+'+'+(numbers.length-1);
                const position=group.reduce((sum,marker)=>sum+marker.xp,0)/group.length;
                const description=group.map(marker=>marker.description).join('\n\n');
                const element=node('text',{x:position,y:bounds.top-5,'text-anchor':'middle',
                    class:'plot-curriculum-label','aria-label':description},label);
                addTitle(element,description);
            }
        }
        const showPoints=series.reduce((n,run)=>n+run.valid.length,0)<=300;
        const stats=new Map();
        // Draw statistical overlays after the raw traces, so spikes and
        // individual samples cannot obscure selected means.
        const overlays=[];
        for(const run of series) {
            const mean=meanFor(run.valid);
            if(showAverage&&mean!==null)
                overlays.push({tag:'line',attrs:{
                    x1:bounds.left,y1:y(mean),x2:bounds.right,y2:y(mean),
                    stroke:run.color,'stroke-dasharray':'8 5',
                    class:'plot-average'}});
            const rollingByPoint=new Map();
            stats.set(run,{mean,rollingByPoint});
            if(showRolling) {
                let samples=[],sum=0,denominatorSum=0,part=[],lastStep=null,lastAxis=null;
                const flush=()=>{
                    if(discreteEvaluation&&part.length) {
                        // Evaluation rolling values exist only at measured
                        // checkpoints. Show each mean as a ring rather than
                        // drawing a line through unevaluated checkpoints.
                        // Batch rings into one path to keep SVG work bounded.
                        const d=part.map(sample=>{
                            const cx=x(sample.axis),cy=y(sample.mean);
                            return 'M'+(cx-5.5).toFixed(1)+' '+cy.toFixed(1)+
                                ' a5.5 5.5 0 1 0 11 0 a5.5 5.5 0 1 0 -11 0';
                        }).join(' ');
                        overlays.push({tag:'path',attrs:{d,fill:'none',
                            stroke:run.color,'stroke-width':2.5,
                            class:'plot-evaluation-rolling-points'}});
                    }else if(part.length>1)
                        overlays.push({tag:'path',attrs:{
                            d:part.map((sample,i)=>
                                (i?'L':'M')+x(sample.axis).toFixed(1)+' '+
                                y(sample.mean).toFixed(1)).join(' '),
                            stroke:run.color,class:'plot-rolling'}});
                    else if(part.length===1)
                        overlays.push({tag:'circle',attrs:{
                            cx:x(part[0].axis),cy:y(part[0].mean),
                            r:4,fill:run.color,class:'plot-rolling-point'}});
                    part=[];
                };
                const reset=()=>{
                    flush();samples=[];sum=0;denominatorSum=0;lastStep=null;
                    lastAxis=null;
                };
                for(const point of run.valid) {
                    const step=point.steps_completed;
                    const axis=hubComparisonAxisValue(point,xKey);
                    const valid=usable(point)&&Number.isSafeInteger(step)&&step>=0;
                    if(point.break_before)reset();
                    // Metrics can be published less often than CPU/host telemetry.
                    // An unrelated observation is not a discontinuity for this series.
                    if(!valid) {
                        if(throughput&&!point.evaluation_identity)reset();
                        continue;
                    }
                    if(lastStep!==null&&
                        (step<lastStep||!Number.isFinite(axis)||axis<lastAxis||
                         !weighted&&(step===lastStep||axis===lastAxis)))
                        reset();
                    // Historical chart decimation deliberately varies the
                    // spacing between retained observations. A rolling
                    // N-sample mean must not restart at those boundaries:
                    // only invalid metrics, explicit segment breaks and
                    // non-increasing progress are discontinuities.
                    const value=pointValue(point);
                    const weight=weighted?weightedSample(point):{numerator:value,denominator:1};
                    if(!weight||!(weight.denominator>0)){reset();continue;}
                    samples.push(weight);
                    sum+=weight.numerator;denominatorSum+=weight.denominator;
                    if(samples.length>rollingSamples) {
                        const removed=samples.shift();
                        sum-=removed.numerator;denominatorSum-=removed.denominator;
                    }
                    // The first valid pair starts the rolling curve.
                    // While fewer than N samples exist, use the available
                    // consecutive samples and display their actual count.
                    if(samples.length>=(throughput?1:2)) {
                        const rollingValue=sum/denominatorSum;
                        rollingByPoint.set(point,{
                            value:rollingValue,count:samples.length,
                        });
                        part.push({axis,mean:rollingValue});
                    }
                    lastStep=step;lastAxis=axis;
                }
                flush();
            }
            if(discreteEvaluation) {
                // Make successive measured checkpoints legible at a glance.
                // Dashed paths are a visual ordering guide, never additional
                // evaluation samples or an inferred score between checkpoints.
                let segment=[],previousX=null,previousRuntime=null;
                const drawGuide=()=>{
                    if(segment.length>1)
                        node('path',{d:segment.map((point,i)=>
                            (i?'L':'M')+
                            x(hubComparisonAxisValue(point,xKey)).toFixed(1)+' '+
                            y(pointValue(point)).toFixed(1)).join(' '),
                            fill:'none',stroke:run.color,
                            'stroke-width':2,'stroke-dasharray':'6 5',
                            class:'plot-evaluation-guide'});
                    segment=[];
                };
                const recorded=run.valid.filter(usable);
                for(const point of recorded) {
                    const currentX=hubComparisonAxisValue(point,xKey);
                    const runtime=point.evaluation_identity.suite_sha256+':'+point.evaluation_identity.runtime_sha256;
                    if(point.break_before||previousX!==null&&
                        (currentX<=previousX||runtime!==previousRuntime))drawGuide();
                    segment.push(point);
                    previousX=currentX;previousRuntime=runtime;
                }
                drawGuide();
                // One batched SVG path per run keeps discrete checkpoints
                // visible even on saturated 100% and all-zero plots.
                for(const point of recorded) {
                    const cx=x(hubComparisonAxisValue(point,xKey));
                    const cy=y(pointValue(point));
                    const runtime=runtimeIndex(point);
                    // Distinct runtime shapes use the same run colour.
                    // Full fingerprint remains in the checkpoint inspector.
                    const shape=runtime%3;
                    const dot=shape===0?node('circle',{cx,cy,r:5,fill:run.color}):
                        shape===1?node('rect',{x:cx-4.5,y:cy-4.5,width:9,height:9,fill:run.color}):
                        node('path',{d:'M'+cx+' '+(cy-6)+' L'+(cx+6)+' '+cy+
                            ' L'+cx+' '+(cy+6)+' L'+(cx-6)+' '+cy+' Z',fill:run.color});
                    const title=document.createElementNS(ns,'title');
                    title.textContent=hubEvaluationRuntimeLabel(displayIdentity?.runtimeShas||[],
                        point.evaluation_identity.runtime_sha256);
                    dot.append(title);
                    if(runtime>=3){dot.setAttribute('fill','white');dot.setAttribute('stroke',run.color);}
                }
                continue;
            }
            let part=[],previousX=null;
            const flush=()=>{
                if(part.length>1)
                    node('path',{d:part.map((p,i)=>(i?'L':'M')+
                        x(hubComparisonAxisValue(p,xKey)).toFixed(1)+' '+
                        y(pointValue(p)).toFixed(1)).join(' '),
                        stroke:run.color,class:'plot-line'});
                else if(part.length===1&&!showPoints)
                    node('circle',{cx:x(hubComparisonAxisValue(part[0],xKey)),
                        cy:y(pointValue(part[0])),r:3.5,
                        fill:run.color,class:'plot-point'});
                part=[];
            };
            for(const point of run.valid) {
                const currentX=hubComparisonAxisValue(point,xKey);
                if(point.break_before)flush();
                // Connect consecutive *recorded values for this metric*, not
                // adjacent multi-metric Hub observations. Missing values are
                // not interpolated; explicit segment breaks remain separate.
                if(!usable(point)) {
                    if(throughput&&!point.evaluation_identity){flush();previousX=null;}
                    continue;
                }
                if(previousX!==null&&(currentX<previousX||(!throughput&&currentX===previousX)))flush();
                previousX=currentX;
                part.push(point);
                if(showPoints)
                    node('circle',{cx:x(hubComparisonAxisValue(point,xKey)),
                        cy:y(pointValue(point)),
                        r:3.5,fill:run.color,class:'plot-point'});
            }
            flush();
        }
        for(const overlay of overlays) {
            if(overlay.tag!=='circle'&&
                overlay.attrs.class!=='plot-evaluation-rolling-points')
                node(overlay.tag,{...overlay.attrs,
                    stroke:'white',class:overlay.attrs.class+'-halo'});
            node(overlay.tag,overlay.attrs);
        }
        const perRun=series.map(run=>({
            run,
            points:run.valid.filter(usable).map(point=>({
                point,cx:x(hubComparisonAxisValue(point,xKey)),
                cy:y(pointValue(point)),
                value:pointValue(point),
                axis:hubComparisonAxisValue(point,xKey),
            })),
        }));
        // Export the same usable points and already-calculated overlays
        // that produced this SVG. No duplicated smoothing or weighting logic.
        const chartProject=project;
        svg._hubChartExport={rows:()=>perRun.flatMap(({run,points})=>{
            const summary=stats.get(run);
            return points.map(({point,value,axis})=>{
                const rolling=summary?.rollingByPoint.get(point);
                const weight=weightedSample(point);
                const evaluation=point.evaluation_identity;
                return {project_id:chartProject,metric:genericKey,slot:run.slot,
                    job_id:run.job.id,run_name:run.job.run_name,
                    configuration_name:run.job.configuration_name,x_axis:xKey,x_value:axis,
                    steps_completed:point.steps_completed,source_modified_at:point.source_modified_at,
                    segment_id:point.segment_id,break_before:Boolean(point.break_before),
                    value,unit:throughput?'rate':point.metrics?.[genericKey]?.unit,
                    numerator:weight?.numerator,denominator:weight?.denominator,
                    sample_mean:showAverage?summary?.mean:null,
                    rolling_mean:showRolling?rolling?.value:null,
                    rolling_samples:showRolling?rolling?.count:null,
                    evaluation_suite_id:evaluation?.suite_id,
                    evaluation_suite_sha256:evaluation?.suite_sha256,
                    evaluation_runtime_sha256:evaluation?.runtime_sha256,
                    evaluation_checkpoint_sha256:evaluation?.checkpoint_sha256,
                    evaluation_trials:evaluation?.trials,evaluation_successes:evaluation?.successes};
            });
        })};
        // Whole plot is hoverable; select a separate nearest x-axis sample
        // for every run instead of showing only one run under the pointer.
        node('rect',{x:bounds.left,y:bounds.top,width:bounds.right-bounds.left,
            height:bounds.bottom-bounds.top,fill:'transparent',
            class:'plot-hover-area'});
        const guide=node('line',{x1:bounds.left,x2:bounds.left,
            y1:bounds.top,y2:bounds.bottom,class:'plot-crosshair',
            visibility:'hidden','pointer-events':'none'});
        const markers=perRun.map(({run})=>node('circle',{
            cx:bounds.left,cy:bounds.bottom,r:5,fill:'white',
            stroke:run.color,'stroke-width':2,
            visibility:'hidden','pointer-events':'none',
        }));
        const hide=()=>{
            if(tooltip.dataset.pinned==='true')return;
            tooltip.hidden=true;
            guide.setAttribute('visibility','hidden');
            for(const marker of markers)marker.setAttribute('visibility','hidden');
        };
        const clearPin=()=>{
            delete tooltip.dataset.pinned;
            delete tooltip.dataset.pinnedFraction;
            tooltip.classList.remove('hub-plot-tooltip-pinned');
            tooltip.hidden=true;
            guide.setAttribute('visibility','hidden');
            for(const marker of markers)marker.setAttribute('visibility','hidden');
        };
        let lastMouseX=null,lastClientX=null,lastClientY=null;
        const format=value=>Number(value).toLocaleString(undefined,{
            maximumFractionDigits:2,
        });
        const formattedValue=value=>{
            const unit=units[0]||'';
            return unit==='ratio'
                ?format(value*100)+'% ('+format(value)+')'
                :format(value)+(unit==='seconds'?' s':unit==='rate'?' /s':
                    unit==='mb'?' MiB':unit==='watts'?' W':
                    unit==='scalar'||unit==='count'?'':' '+unit);
        };
        const inspectAt=(mouseX,clientX,clientY,preservePinnedContent=false)=>{
            const chosen=perRun.map(({run,points})=>{
                let closest=null,distance=Infinity;
                for(const point of points) {
                    const delta=Math.abs(mouseX-point.cx);
                    if(delta<distance){distance=delta;closest=point;}
                }
                return {run,closest};
            });
            if(!chosen.some(item=>item.closest))return hide();
            guide.setAttribute('x1',mouseX);
            guide.setAttribute('x2',mouseX);
            guide.setAttribute('visibility','visible');
            for(let i=0;i<chosen.length;i++) {
                const point=chosen[i].closest;
                if(point) {
                    markers[i].setAttribute('cx',point.cx);
                    markers[i].setAttribute('cy',point.cy);
                }
                markers[i].setAttribute('visibility',point?'visible':'hidden');
            }
            // Keep the inspected samples and scrollbar exactly where the
            // user pinned them; the underlying chart can keep refreshing.
            if(preservePinnedContent)return;
            const pinned=tooltip.dataset.pinned==='true';
            const heading=document.createElement('div');
            heading.className='hub-plot-tooltip-heading';
            const headingText=document.createElement('strong');
            headingText.textContent='Nearest recorded sample for each run';
            heading.append(headingText);
            if(pinned) {
                const close=document.createElement('button');
                close.type='button';
                close.className='hub-plot-tooltip-unpin';
                close.textContent='Unpin';
                close.title='Close the pinned inspector (Escape)';
                close.addEventListener('click',clearPin);
                heading.append(close);
            }
            const selectedEvaluations=chosen.flatMap(({closest})=>
                closest?.point.evaluation_identity?[closest.point.evaluation_identity]:[]);
            const comparison=document.createElement('div');
            comparison.className='hub-plot-tooltip-detail';
            comparison.textContent=hubEvaluationComparisonStatus(selectedEvaluations);
            const rows=chosen.map(({run,closest})=>{
                const item=document.createElement('div');
                item.className='hub-plot-tooltip-run';
                const title=document.createElement('div');
                title.className='hub-plot-tooltip-run-title';
                const swatch=document.createElement('span');
                swatch.className='hub-plot-legend-swatch';
                swatch.style.borderColor=run.color;
                title.append(swatch,document.createTextNode(
                    'Run '+run.slot+' · '+hubJobLabel(run.job)));
                item.append(title);
                const line=value=>{
                    const detail=document.createElement('div');
                    detail.className='hub-plot-tooltip-detail';
                    detail.textContent=value;
                    item.append(detail);
                };
                if(!closest) {
                    line('No recorded metric samples for this run');
                    return item;
                }
                line((displayIdentity?.metricName||genericKey)+
                    ': '+formattedValue(closest.value));
                line(axisLabel+': '+format(closest.axis));
                const timestamp=closest.point.source_modified_at;
                line('Published: '+(timestamp&&!Number.isNaN(Date.parse(timestamp))
                    ?new Date(timestamp).toLocaleString():'unknown'));
                const evaluated=closest.point.evaluation_identity;
                if(evaluated) {
                    line('Evaluation suite: '+(displayIdentity?.suiteName||hubEvaluationSuiteDisplayName(runs,run,evaluated)));
                    if(mixedRuntimes||!evaluated.runtime_sha256)
                        line(hubEvaluationRuntimeLabel(displayIdentity?.runtimeShas||[],
                            evaluated.runtime_sha256));
                    if(xKey!=='steps_completed')
                        line('Checkpoint update: '+format(closest.point.steps_completed));
                    line('Successes / trials: '+evaluated.successes+' / '+evaluated.trials);
                    if(evaluated.comparison_status==='superseded')
                        line('Earlier evaluation'+(Number.isSafeInteger(evaluated.superseded_by_steps_completed)
                            ?'; newer evaluated checkpoint at update '+format(evaluated.superseded_by_steps_completed):''));
                    if(evaluated.source_kind==='historical_checkpoint_audit')
                        line('Source: imported historical audit (not Hub-verified execution)');
                    if(pinned) {
                        const historical=run.job.source_suites?.find(suite=>
                            suite.suite_id===evaluated.suite_id&&
                            suite.suite_sha256===evaluated.suite_sha256);
                        const canonical=evaluated.suite_definition_canonical||historical?.definition;
                        const inspector=document.createElement('details');
                        const summary=document.createElement('summary');
                        summary.textContent='Technical provenance';
                        const definition=document.createElement('pre');
                        let manifest=canonical||'Full frozen suite definition not archived.';
                        if(canonical)try {manifest=JSON.stringify(JSON.parse(canonical),null,2);}catch {}
                        definition.textContent=[
                            'Suite ID: '+evaluated.suite_id,
                            'Frozen suite SHA-256: '+evaluated.suite_sha256,
                            'Checkpoint SHA-256: '+(evaluated.checkpoint_sha256||'unreported'),
                            'Evaluator runtime SHA-256: '+(evaluated.runtime_sha256||'unreported'),
                            'Evaluation dispatch: '+(evaluated.dispatch_id||'unreported'),
                            ...(evaluated.source_kind==='historical_checkpoint_audit'?[
                                'Source report SHA-256: '+evaluated.source_report_sha256,
                                'Source checkpoint: '+evaluated.source_checkpoint_name,
                            ]:[]),
                            ...(evaluated.superseded_by_checkpoint_sha256?[
                                'Newer checkpoint SHA-256: '+evaluated.superseded_by_checkpoint_sha256,
                            ]:[]),
                            'Evaluated at: '+(evaluated.evaluated_at||'unreported'),
                            '',manifest,
                        ].join('\n');
                        definition.style.whiteSpace='pre-wrap';
                        definition.style.wordBreak='break-word';
                        definition.style.maxHeight='240px';
                        definition.style.overflow='auto';
                        inspector.append(summary,definition);
                        item.append(inspector);
                    }
                }else line('Segment: '+(closest.point.segment_id||'unknown'));
                const summary=stats.get(run);
                if(showAverage&&summary?.mean!==null&&summary?.mean!==undefined)
                    line((throughput?'Elapsed-time mean: ':'Sample mean: ')+formattedValue(summary.mean));
                if(showRolling) {
                    const rolling=summary?.rollingByPoint.get(closest.point);
                    line((throughput?'Rolling throughput (':'Rolling mean (')+
                        (rolling?.count||0)+' / '+rollingSamples+(throughput?' intervals): ':' samples): ')+
                        (rolling===undefined
                            ?'Unavailable (needs consecutive recorded samples)'
                            :formattedValue(rolling.value)));
                }
                return item;
            });
            const originalScroll=tooltip.scrollTop;
            tooltip.replaceChildren(heading,...(selectedEvaluations.length?[comparison]:[]),...rows);
            tooltip.hidden=false;
            tooltip.classList.toggle('hub-plot-tooltip-pinned',pinned);
            tooltip.tabIndex=0;
            tooltip.scrollTop=pinned?originalScroll:0;
            if(!pinned) {
                const parent=svg.parentElement;
                const box=parent.getBoundingClientRect();
                const tipWidth=tooltip.offsetWidth||460;
                const tipHeight=tooltip.offsetHeight||230;
                tooltip.style.left=Math.max(8,Math.min(
                    parent.clientWidth-tipWidth-8,clientX-box.left+14))+'px';
                tooltip.style.top=Math.max(8,Math.min(
                    parent.clientHeight-tipHeight-8,clientY-box.top+14))+'px';
            }
        };
        svg.onpointerleave=hide;
        svg.onpointermove=event=>{
            if(tooltip.dataset.pinned==='true')return;
            const rect=svg.getBoundingClientRect();
            const mouseX=(event.clientX-rect.left)*width/rect.width;
            const mouseY=(event.clientY-rect.top)*330/rect.height;
            if(mouseX<bounds.left||mouseX>bounds.right||
                mouseY<bounds.top||mouseY>bounds.bottom)return hide();
            lastMouseX=mouseX;lastClientX=event.clientX;
            lastClientY=event.clientY;
            inspectAt(mouseX,event.clientX,event.clientY);
        };
        svg.onclick=()=>{
            if(tooltip.dataset.pinned==='true')return clearPin();
            if(tooltip.hidden||!Number.isFinite(lastMouseX))return;
            tooltip.dataset.pinned='true';
            tooltip.dataset.pinnedFraction=String(
                (lastMouseX-bounds.left)/(bounds.right-bounds.left));
            inspectAt(lastMouseX,lastClientX,lastClientY);
        };
        svg.onkeydown=event=>{
            if(event.key==='Escape')clearPin();
        };
        tooltip.onkeydown=event=>{
            if(event.key==='Escape')clearPin();
        };
        if(wasPinned) {
            const fraction=Number(tooltip.dataset.pinnedFraction);
            if(Number.isFinite(fraction)&&fraction>=0&&fraction<=1) {
                const mouseX=bounds.left+fraction*(bounds.right-bounds.left);
                const rect=svg.getBoundingClientRect();
                inspectAt(mouseX,rect.left+mouseX*rect.width/width,
                    rect.top+100,true);
                tooltip.scrollTop=previousScroll;
            }else clearPin();
        }
    }
    function exportComparison(format) {
        if(!state)
            throw Error('Select an available project comparison.');
        const metrics=selectedComparisonMetrics().map(key=>key.slice(7));
        if(format==='csv'&&!metrics.length)
            throw Error('Select at least one recorded metric for CSV export.');
        const chosen=new Set(metrics);
        const jobs=project==='bees'?(state.bees?.runs||[]):
            [...state.jobs,...(state.historical_evaluation_jobs||[])]
                .filter(job=>job.project_id===project);
        const samples=comparisonProject===project&&comparisonData?.samples||[];
        const byJob=new Map(samples.map(sample=>
            [sample.job_id,sample.points||[]]));
        const evalByJob=new Map((comparisonProject===project&&
            comparisonData?.evaluations||[]).map(sample=>
            [sample.job_id,sample.points||[]]));
        const evalTotalsByJob=new Map((comparisonProject===project&&
            comparisonData?.evaluations||[]).map(sample=>
            [sample.job_id,sample.total_records??(sample.points||[]).length]));
        const issuesByJob=new Map((comparisonProject===project&&
            comparisonData?.evaluation_diagnostics||[]).map(sample=>
            [sample.job_id,sample.events||[]]));
        const runs=compareSlots.map(slot=>{
            const id=$('hub-compare-'+slot).value;
            const job=jobs.find(item=>item.id===id);
            if(!job)return null;
            return {
                slot:slot.toUpperCase(),job_id:job.id,
                configuration_name:job.configuration_name,
                run_name:job.run_name||null,
                configuration_sha256:job.configuration_sha256||null,
                assigned_machine_id:job.assigned_machine_id||null,
                artifact_lineage_root_id:job.artifact_lineage_root_id||job.id,
                continuation_of_job_id:job.continuation_of_job_id||null,
                continuation_mode:job.continuation_of_job_id
                    ?job.continuation_mode||'exact':null,
                // Export only explicitly frozen environment overrides;
                // fields omitted here use the adapter's pinned base defaults.
                environment_overrides:Object.fromEntries(
                    Object.entries(job.frozen_parameters?.design_overrides||{})
                        .filter(([key])=>!key.startsWith('training.'))),
                trial_batch:job.trial_batch||null,
                resource_bundle:job.resource_bundle||null,
                status:job.status,
                execution_diagnostic:job.execution_diagnostic||null,
                ...(project==='tinybrains'?{
                    profile_sha256:job.frozen_parameters?.profile_sha256||null,
                    training_stage:job.frozen_parameters?.training_stage||null,
                }:{}),
                final_resource_usage:job.final_resource_usage||null,
                evaluation_stop:job.evaluation_stop||null,
                evaluation_monitor:job.evaluation_monitor||null,
                evaluation_suite_definitions:job.evaluation_suite_definitions||null,
                checkpoint_model_sha256:job.checkpoint_model_sha256||null,
                expected_parent_model_sha256:job.expected_parent_model_sha256||null,
                candidate_selection:job.candidate_selection||null,
                last_evaluation:job.last_evaluation||null,
                evaluation_stop_evidence:job.evaluation_stop_evidence||null,
                evaluation_regression_stop_evidence:
                    job.evaluation_regression_stop_evidence||null,
                evaluation_candidates:job.evaluation_candidates||null,
                stop_requested_at:job.stop_requested_at||null,
                evaluation_history:evalByJob.get(id)||[],
                evaluation_history_total_records:evalTotalsByJob.get(id)??0,
                evaluation_history_export_is_sampled:
                    (evalTotalsByJob.get(id)??0)>(evalByJob.get(id)||[]).length,
                evaluation_diagnostics:issuesByJob.get(id)||[],
                evaluation_open_diagnostics:(comparisonProject===project
                    ?comparisonData?.evaluation_open_diagnostics||[]:[])
                    .find(item=>item.job_id===id)?.events||[],
                historical_evaluation_only:job.evaluation_history_only===true,
                historical_source_report_sha256:job.source_report_sha256||null,
                historical_suite_definitions:job.source_suites||null,
                points:hubComparisonPoints({job,points:byJob.get(id)||[],
                    evaluation_points:evalByJob.get(id)||[]})
                    .map(point=>({...point,
                        x_value:hubComparisonAxisValue(
                            point,$('hub-compare-x-axis').value),
                        metrics:Object.fromEntries(
                        Object.entries(point.metrics||{})
                            .filter(([name])=>chosen.has(name))),
                        ...(point.metric_weights?{metric_weights:Object.fromEntries(
                            Object.entries(point.metric_weights).filter(([name])=>chosen.has(name)))}:{})})),
            };
        }).filter(Boolean);
        if(!runs.some(run=>run.points.length||(format==='json'&&
            (run.evaluation_diagnostics.length||hubComparisonTerminal(run)||
                hubComparisonEvaluation(run)))))
            throw Error(format==='csv'?'No recorded samples for the selected runs.':
                'Select a job with recorded samples, evaluation receipts, evaluator diagnostics or a terminal outcome.');
        const exported={
            schema_version:1,project_id:project,
            exported_at:new Date().toISOString(),
            x_axis:$('hub-compare-x-axis').value,
            metric:selectedComparisonMetrics()[0]||null,metrics,
            source:'Experiment Hub validated project metrics',
            interpretation:'Training curves and independent evaluation records are observational. Their horizontal axis is a recorded counter or trainer time measurement, never Hub heartbeat time. Evaluation curves are checkpoint-bound and only directly comparable across matching frozen suite definitions. This comparison export contains bounded chart observations, not necessarily the complete durable independent evaluation archive; see each run evaluation_history_total_records and use the complete job diagnostics export for all native-job observations. Failed attempts have verified checkpoint identities but no score; unavailable receipt diagnostics have neither score nor checkpoint identity. Neither diagnostic can authorize Stop or promotion.',
            runs,
            candidate_selection_plans:(state.candidate_selections||[]).filter(p=>
                p.candidate_job_ids?.some(id=>runs.some(r=>r.job_id===id))),
        };
        const content=format==='csv'?hubComparisonCsv(exported):
            JSON.stringify(exported,null,2)+String.fromCharCode(10);
        const blob=new Blob([content],{type:format==='csv'
            ?'text/csv;charset=utf-8':'application/json;charset=utf-8'});
        const url=URL.createObjectURL(blob);
        const link=document.createElement('a');
        link.href=url;
        const slug=value=>String(value||'run').normalize('NFKD')
            .toLowerCase().replace(/[^a-z0-9]+/g,'-')
            .replace(/^-+|-+$/g,'').slice(0,32).replace(/-+$/g,'')||'run';
        const labels=runs.slice(0,2).map(run=>
            slug(run.run_name||run.configuration_name));
        link.download=project+'-'+labels.join('-vs-')+
            (runs.length>2?'-plus-'+(runs.length-2)+'-more':'')+
            '-'+exported.exported_at.replace(/[-:.]/g,'')
                .replace('Z','z').toLowerCase()+
            '-comparison.'+format;
        document.body.append(link);
        try{link.click();}finally{
            link.remove();
            setTimeout(()=>URL.revokeObjectURL(url),1000);
        }
        feedback('hub-compare-export-message','Exported '+runs.length+
            ' selected runs as '+format.toUpperCase()+
            '. Training metrics and checkpoint-bound independent evaluations are observational; neither grants model promotion authority.');
    }
    // The coordinator invokes only an installed trusted exporter. No browser
    // request can choose a filesystem path, executable or checkpoint filename.
    async function prepareCompleteJobExport(payload,onProgress) {
        if(completeJobExportActive)throw Error('A diagnostic export is already preparing.');
        completeJobExportActive=true;
        try {
            const requested=await action('hub/exports',payload);
            // Poll the read-only export rather than holding an HTTP download
            // response open while the coordinator builds the ZIP parts.
            for(let attempt=0;attempt<900;attempt++) {
                await new Promise(resolve=>setTimeout(resolve,2000));
                const response=await fetch('/api/hub/exports/'+requested.id,
                    {cache:'no-store'});
                const result=await response.json();
                if(!response.ok)throw Error(result.error||response.statusText);
                if(result.status==='failed')
                    throw Error(result.error||'Job archive generation failed.');
                if(result.status==='ready')return result;
                if(attempt%15===0)onProgress(
                    'Preparing ZIP archives; project-owned histories remain untouched.');
            }
            throw Error('Export is still preparing. Check the export status before starting another.');
        }finally {
            completeJobExportActive=false;
        }
    }
    function renderCompleteJobExportResult(message,result,includeReplays) {
        message.replaceChildren(document.createTextNode(
            result.parts.length+' independently downloadable ZIP part(s), each at most 500 MB. '+
            (includeReplays
                ?Number.isSafeInteger(result.replay_files_included)
                    ?result.replay_files_included+
                        ' locally available raw replay file(s) included. '
                    :'Replay inclusion requested; check the ZIP manifest for availability. '
                :'Raw replay files excluded. ')+
            (result.missing_artifact_job_ids?.length
                ?'Some jobs have no local artifacts: '+
                  result.missing_artifact_job_ids.join(', ')+'. ':'')+
            (result.missing_sources?.length
                ?'Unavailable log sources: '+result.missing_sources
                    .slice(0,8).map(item=>item.job_id.slice(-8)+
                        '/'+item.label+' ('+item.reason+')').join(', ')+
                    ((result.missing_source_count||result.missing_sources.length)>8
                        ?' and '+((result.missing_source_count||result.missing_sources.length)-8)+' more':'')+
                    '. See the ZIP manifest for details. ':'')+
            (result.files_extended_during_copy_count
                ?result.files_extended_during_copy_count+
                    ' log file(s) grew during export; only their captured byte prefixes are included. '+
                    'See export-manifest.json for file details. ':'')+
            (result.episode_logs_omitted
                ?'Compact export omitted '+result.episode_logs_omitted+
                    ' original per-episode log segments ('+
                    (result.episode_bytes_omitted/1e6).toFixed(1)+
                    ' MB of source bytes). Their lossless originals remain available with the full-episode export option. '
                :'')+
            'Select each part: '));
        for(const [i,part] of result.parts.entries()) {
            const link=document.createElement('a');
            link.href='/api/hub/exports/'+result.id+'/part/'+(i+1);
            link.textContent=part.name+' ('+(part.bytes/1e6).toFixed(1)+' MB)';
            link.rel='noopener';
            link.style.marginRight='12px';
            message.append(link);
        }
    }
    // The Monitor rows are rebuilt on every Hub poll. Retain these controls
    // by job ID so in-progress exports and completed download links survive.
    function controlsForRunLogExport(job) {
        if(runLogExportControls.has(job.id))return runLogExportControls.get(job.id);
        const message=document.createElement('p');
        message.setAttribute('role','status');
        message.hidden=true;
        const fullEpisodesLabel=document.createElement('label');
        const fullEpisodes=document.createElement('input');
        fullEpisodes.type='checkbox';
        fullEpisodesLabel.title='Include individual Bees episode records in the ZIP. The default compact export retains cumulative gameplay metrics, performance history, errors and evaluations.';
        fullEpisodesLabel.hidden=!['bees_native','bees_rollout'].includes(job.project_id);
        fullEpisodesLabel.append(fullEpisodes,document.createTextNode(' Full episode records (large)'));
        const control=button('Export run logs',async()=>{
            message.hidden=false;
            control.disabled=true;
            message.textContent='Preparing diagnostic logs and all recorded metrics'+
                (fullEpisodes.checked?' including individual episode records':' (compact, without individual episode records)')+
                '; raw replays excluded.';
            try {
                const result=await prepareCompleteJobExport({
                    project_id:job.project_id,job_ids:[job.id],
                    metrics:[],all_recorded_metrics:true,include_replays:false,
                    compact_episode_logs:!fullEpisodes.checked,
                },text=>{message.textContent=text;});
                renderCompleteJobExportResult(message,result,false);
            }catch(error) {
                message.textContent=String(error.message||error);
            }finally {
                control.disabled=false;
            }
        });
        control.title='Export recorded diagnostics, failure logs, gameplay counters and metrics; individual episode records are optional.';
        const controls={control,message,fullEpisodesLabel};
        runLogExportControls.set(job.id,controls);
        return controls;
    }
    async function exportCompleteComparison(latestOnly=false) {
        if(completeJobExportActive)throw Error('A diagnostic export is already preparing.');
        let ids=compareSlots.map(slot=>$('hub-compare-'+slot).value).filter(Boolean);
        if(latestOnly) {
            const jobs=project==='bees'?(state?.bees?.runs||[]):(state?.jobs||[])
                .filter(job=>job.project_id===project);
            const latest=latestComparisonJob(jobs.filter(job=>ids.includes(job.id)));
            if(!latest)throw Error('Select a training run to export.');
            ids=[latest.id];
        }
        if(!ids.length||new Set(ids).size!==ids.length)
            throw Error('Choose at least one distinct managed job.');
        $('hub-compare-export-full').disabled=true;
        $('hub-compare-export-latest').disabled=true;
        const message=$('hub-compare-export-message');
        try {
            const includeReplays=$('hub-compare-export-replays').checked;
            const compactEpisodes=!$('hub-compare-export-episodes').checked;
            feedback('hub-compare-export-message',
                (latestOnly?'Preparing latest selected run archive':'Preparing complete job archives')+
                (includeReplays?' with available raw replays':' without raw replays')+
                (compactEpisodes?' (compact episode history)':' (full individual episode history)')+
                '; no training files will be modified.');
            const result=await prepareCompleteJobExport({
                project_id:project,job_ids:ids,
                metrics:exportAllMetricsToggle.checked?[]:
                    selectedComparisonMetrics().map(key=>key.slice(7)),
                all_recorded_metrics:exportAllMetricsToggle.checked,
                include_replays:includeReplays,
                compact_episode_logs:compactEpisodes,
            },text=>feedback('hub-compare-export-message',text));
            renderCompleteJobExportResult(message,result,includeReplays);
        }finally {
            renderComparison();
        }
    }
    const tinyBrainsPicker=document.createElement('fieldset');
    tinyBrainsPicker.className='hub-tinybrains-picker';
    tinyBrainsPicker.hidden=true;
    const tinyBrainsLegend=document.createElement('legend');
    tinyBrainsLegend.textContent='TinyBrains CPU / GPU job';
    const tinyBrainsSelect=document.createElement('select');
    const tinyBrainsImport=document.createElement('select');
    const tinyBrainsUpdates=document.createElement('input');
    const tinyBrainsThreads=document.createElement('input');
    const tinyBrainsDevice=document.createElement('select');
    const tinyBrainsStage=document.createElement('select');
    const tinyBrainsCustomMaps=document.createElement('input');
    const tinyBrainsMapSelect=document.createElement('select');
    const tinyBrainsOpponentFields=document.createElement('div');
    tinyBrainsOpponentFields.className='hub-training-opponent-pool';
    tinyBrainsCustomMaps.type='checkbox';
    tinyBrainsMapSelect.multiple=true;
    tinyBrainsMapSelect.size=10;
    tinyBrainsStage.append(
        new Option('Stage 5 — Full multiplayer maps (default)','full_multiplayer'),
        new Option('Stage 1 — Basic tiny, two players','basic_tiny'),
        new Option('Stage 2 — Tiny two-player maps','tiny_two_player'),
        new Option('Stage 3 — Small two-player maps','small_two_player'),
        new Option('Stage 4 — All two-player maps','all_two_player'));
    tinyBrainsDevice.append(new Option('From resource allocation',''),
        new Option('CPU only','cpu'),
        new Option('Dedicated two-GPU split PPO (CUDA/ROCm)','dual'),
        new Option('Multi-GPU PPO + local collectors (3–8 exclusive)','multi'));
    tinyBrainsThreads.type='number';
    tinyBrainsThreads.min='1';
    tinyBrainsThreads.max='256';
    tinyBrainsThreads.step='1';
    tinyBrainsThreads.placeholder='Profile default';
    tinyBrainsUpdates.type='number';
    tinyBrainsUpdates.min='1';
    tinyBrainsUpdates.max='10000000';
    tinyBrainsUpdates.step='1';
    tinyBrainsUpdates.value='1';
    const tinyBrainsUse=button('Use profile and update count',()=>{
        const [profile,digest]=tinyBrainsSelect.value.split(':');
        const updates=tinyBrainsUpdates.valueAsNumber;
        const hasThreads=tinyBrainsThreads.value.trim()!=='';
        const threads=hasThreads?tinyBrainsThreads.valueAsNumber:null;
        const cpuFallback=tinyBrainsDevice.value==='cpu';
        const dualGpu=tinyBrainsDevice.value==='dual';
        const stage=JSON.parse($('hub-config-json').value).training_stage||tinyBrainsStage.value;
        const multiGpu=tinyBrainsDevice.value==='multi';
        if(hasThreads&&(!Number.isSafeInteger(threads)||threads<1||threads>256)) {
            feedback('hub-config-message','CPU threads must be a whole number from 1 to 256.');
            return;
        }
        if(hasThreads&&!(state?.machines||[]).some(machine=>
            machine.status==='connected'&&machine.tinybrains_profiles?.[profile]===digest&&
            machine.tinybrains_thread_overrides?.includes(profile))) {
            feedback('hub-config-message','No connected worker approves CPU thread overrides for this profile.');
            return;
        }
        if(cpuFallback&&!(state?.machines||[]).some(machine=>
            machine.status==='connected'&&machine.tinybrains_profiles?.[profile]===digest&&
            machine.tinybrains_cpu_fallback_profiles?.includes(profile))) {
            feedback('hub-config-message','No connected worker approves CPU-only fallback for this profile.');
            return;
        }
        if(dualGpu&&!(state?.machines||[]).some(machine=>
            machine.status==='connected'&&machine.tinybrains_profiles?.[profile]===digest&&
            machine.tinybrains_dual_gpu_profiles?.includes(profile))) {
            feedback('hub-config-message','No connected CUDA/ROCm worker approves two-GPU split PPO for this profile.');
            return;
        }
        if(stage&&!(state?.machines||[]).some(machine=>
            machine.status==='connected'&&
            ['linux','win32'].includes(machine.agent_platform)&&
            machine.tinybrains_profiles?.[profile]===digest&&
            machine.tinybrains_curriculum_stages?.includes(stage))) {
            feedback('hub-config-message',
                'No connected worker with this approved profile advertises the selected curriculum stage. Install the stage-capable runtime or select existing maps.');
            return;
        }
        if(multiGpu&&!(state?.machines||[]).some(machine=>
            machine.status==='connected'&&machine.tinybrains_profiles?.[profile]===digest&&
            machine.tinybrains_multi_gpu_profiles?.includes(profile))) {
            feedback('hub-config-message','No connected CUDA/ROCm worker approves 3–8 GPU split PPO collectors for this profile.');
            return;
        }
        if(!profile||!digest||!Number.isSafeInteger(updates)||updates<1||updates>10000000) {
            feedback('hub-config-message','Select an approved profile and enter 1–10,000,000 updates.');
            return;
        }
        const [sourceId,sourceDigest]=tinyBrainsImport.value.split(':');
        const current=JSON.parse($('hub-config-json').value);
        $('hub-config-json').value=JSON.stringify({
            profile,profile_sha256:digest,updates,
            ...(hasThreads?{threads}:{}),
            ...(cpuFallback?{device:'cpu'}:dualGpu?{device:'dual'}:
                multiGpu?{device:'multi'}:{}),
            ...(stage?{training_stage:stage}:{}),
            ...(current.profile===profile&&current.profile_sha256===digest&&
                Array.isArray(current.training_map_ids)
                ?{training_map_ids:current.training_map_ids}:{}),
            ...(current.profile===profile&&current.profile_sha256===digest&&
                Array.isArray(current.training_opponent_ids)
                ?{training_opponent_ids:current.training_opponent_ids}:{}),
            ...(current.profile===profile&&current.profile_sha256===digest&&
                current.design_overrides?{design_overrides:current.design_overrides,
                    design_source_sha256:current.design_source_sha256}:{}),
            ...(sourceId&&sourceDigest?{
                import_checkpoint:sourceId,
                import_checkpoint_sha256:sourceDigest,
            }:{}),
        },null,2);
        renderDesignEditor();
        const selected=approvedTinyBrainsProfiles(state?.machines||[])
            .find(([key])=>key===tinyBrainsSelect.value)?.[1];
        feedback('hub-config-message','Profile and update count copied to the draft. '+
            (cpuFallback||!selected?.cudaWorkers
                ?'When queueing, request CPU/RAM without GPUs. '
                :dualGpu
                    ?'When queueing, request two EXCLUSIVE GPUs and sufficient CPU/RAM; one PPO optimizer runs on one GPU, with collection on the other. '
                    :multiGpu
                        ?'When queueing, request 3–8 EXCLUSIVE GPUs and sufficient CPU/RAM; one GPU owns PPO optimization and the remaining GPUs collect in parallel. '
                        :'When queueing, request one GPU (exclusive, or an approved cooperative share) and sufficient CPU/RAM. ')+
            (sourceId
                ?'The source checkpoint SHA-256 is frozen; this draft can initialize a new lineage, not a continuation stage. '
                :'Use a configuration without an import for checkpoint-continuation stages. ')+
            (stage?'The map stage and turn limit are pinned at launch by the trusted runtime; advance only after independent held-out evaluation. ':'')+
            (hasThreads?'The CPU thread override does not change the job CPU quota. ':'')+
            'In Train, queue locally or reserve a group with selected remote collectors. '+
            (weights.length?'Fixed action weights change rollout work shares, not hardware reservations. ':'')+
            'Save the draft to retain these settings.');
    });
    const tinyBrainsFields=document.createElement('div');
    tinyBrainsFields.className='hub-tinybrains-fields';
    for(const [caption,control] of [['Approved profile ',tinyBrainsSelect],
        ['Updates ',tinyBrainsUpdates],['CPU threads (optional) ',tinyBrainsThreads],
        ['Execution device ',tinyBrainsDevice],
        ['Approved checkpoint import (optional) ',tinyBrainsImport]]) {
        const label=document.createElement('label');
        label.append(caption,control);
        tinyBrainsFields.append(label);
    }
    const tinyBrainsActions=document.createElement('div');
    tinyBrainsActions.className='hub-controls';
    tinyBrainsActions.append(tinyBrainsUse);
    tinyBrainsPicker.append(tinyBrainsLegend,tinyBrainsFields,tinyBrainsActions);
    $('hub-config-form').prepend(tinyBrainsPicker);
    function displayTinyBrainsImports() {
        const [profile,digest]=tinyBrainsSelect.value.split(':');
        const previous=tinyBrainsImport.value;
        const options=new Map();
        for(const machine of state?.machines||[]) {
            if(machine.status!=='connected'||machine.tinybrains_profiles?.[profile]!==digest)
                continue;
            for(const [id,source] of Object.entries(machine.tinybrains_imports||{})) {
                if(source.profile!==profile||!source.sha256)continue;
                const key=id+':'+source.sha256;
                options.set(key,id+' · '+source.sha256.slice(0,12));
            }
        }
        refreshSelectOptions(tinyBrainsImport,[
            new Option('Fresh initialization (no import)',''),
            ...[...options].sort(([a],[b])=>a.localeCompare(b))
                .map(([key,label])=>new Option(label,key))]);
        if(options.has(previous))tinyBrainsImport.value=previous;
    }
    tinyBrainsStage.addEventListener('change',()=>{
        try {readDesignControls();feedback('hub-config-message','');}
        catch(error){feedback('hub-config-message',error.message);}
    });
    tinyBrainsCustomMaps.addEventListener('change',()=>{
        tinyBrainsMapSelect.disabled=!tinyBrainsCustomMaps.checked;
        try {readDesignControls();feedback('hub-config-message','');}
        catch(error){feedback('hub-config-message',error.message);}
    });
    tinyBrainsMapSelect.addEventListener('change',()=>{
        try {readDesignControls();feedback('hub-config-message','');}
        catch(error){feedback('hub-config-message',error.message);}
    });
    tinyBrainsSelect.addEventListener('change',displayTinyBrainsImports);
    function displayTinyBrainsProfiles() {
        tinyBrainsPicker.hidden=project!=='tinybrains';
        if(tinyBrainsPicker.hidden)return;
        const prior=tinyBrainsSelect.value;
        const options=approvedTinyBrainsProfiles(state.machines);
        refreshSelectOptions(tinyBrainsSelect,options.length
            ?options.map(([key,{profile,digest,workers,cudaWorkers}])=>new Option(
                profile+' · '+(cudaWorkers?'GPU (CUDA/ROCm)':'CPU')+' · '+digest.slice(0,12)+
                ' · '+workers+(workers===1?' worker':' workers'),key))
            :[new Option('No connected worker advertises a profile','')]);
        if(options.some(([key])=>key===prior))tinyBrainsSelect.value=prior;
        tinyBrainsSelect.disabled=tinyBrainsUse.disabled=!options.length;
        displayTinyBrainsImports();
    }
    // A worker supplies the defaults from its actual installed trainer;
    // the dashboard never invents hyperparameter values or environment rules.
    function designDefinition(parameters={}) {
        // The server persists previously authenticated TinyBrains authoring
        // metadata separately from the live execution-capability snapshot.
        const machines=(state?.machines||[]).filter(machine=>
            machine.status==='connected'&&
                machine.local_executor_enabled===true&&
                machine.installed_projects?.includes(project)||
            project==='tinybrains'&&machine.status==='offline'&&
                machine.agent_enrolled===true&&
                machine.trusted_design_catalog?.tinybrains?.profiles)
            .sort((a,b)=>Number(b.status==='connected')-
                Number(a.status==='connected'));
        for(const machine of machines) {
            if(project==='courier') {
                const entry=machine.design_catalog?.courier;
                if(entry&&(!parameters.config_sha256||
                    entry.config_sha256===parameters.config_sha256))
                    return {entry,machine};
            }else if(project==='bees_native') {
                const entry=machine.design_catalog?.bees_native;
                if([2,3].includes(entry?.native_job_protocol)&&(!entry.activation_status||entry.activation_status==='active')&&
                    (!parameters.worker_sha256||entry.worker_sha256===parameters.worker_sha256)&&
                    (!parameters.trainer_sha256||
                        entry.trainer_sha256===parameters.trainer_sha256)&&
                    (!parameters.worker_payload_sha256||
                        entry.worker_payload_sha256===parameters.worker_payload_sha256)&&
                    (!parameters.wan_release_sha256||
                        entry.wan_release_sha256===parameters.wan_release_sha256)&&
                    (!parameters.runtime_version||
                        entry.runtime_version===parameters.runtime_version)&&
                    (!parameters.wan_key_fingerprint||
                        entry.wan_key_fingerprint===parameters.wan_key_fingerprint))
                    return {entry,machine};
            }else if(project==='tinybrains') {
                const catalog=machine.status==='connected'
                    ?machine.design_catalog?.tinybrains
                    :machine.trusted_design_catalog?.tinybrains;
                const profiles=catalog?.profiles||{};
                for(const [profile,pin] of Object.entries(profiles))
                    if((!parameters.profile||parameters.profile===profile)&&
                        (!parameters.profile_sha256||
                            parameters.profile_sha256===pin.profile_sha256))
                        return {entry:{...catalog,
                            profile_sha256:pin.profile_sha256},
                            machine:{...machine,design_catalog:{tinybrains:catalog}},
                            profile};
            }
        }
        return null;
    }
    function projectDefaultParameters() {
        const choice=designDefinition();
        if(!choice)return {};
        if(project==='bees_native')return {
            worker_sha256:choice.entry.worker_sha256,
            trainer_sha256:choice.entry.trainer_sha256,
            ...(choice.entry.worker_payload_sha256
                ?{worker_payload_sha256:choice.entry.worker_payload_sha256}:{}),
            ...(choice.entry.wan_release_sha256
                ?{wan_release_sha256:choice.entry.wan_release_sha256}:{}),
            runtime_version:choice.entry.runtime_version,
            ...(choice.entry.wan_key_fingerprint
                ?{wan_key_fingerprint:choice.entry.wan_key_fingerprint}:{}),
            max_steps:100000,envs:choice.entry.fields.find(f=>f.key==='envs')?.default??8,
            ...(choice.entry.fields.some(f=>f.key==='local_collectors')
                ?{local_collectors:-1,inference_device:'auto',max_policy_lag:0}:{}),
            seed:42,evaluation_seed:42,device:'cuda',
            hyperparameters:Object.fromEntries(choice.entry.fields.filter(field=>
                field.key.startsWith('hyperparameters.beta_')).map(field=>[
                    field.key.slice('hyperparameters.'.length),field.default])),
        };
        if(project==='courier')return {
            config_sha256:choice.entry.config_sha256,
            seed:42,max_rounds:1000,checkpoint_rounds:250,
        };
        if(project==='tinybrains') {
            const {profile,entry,machine}=choice;
            const found=Object.entries(machine.tinybrains_imports||{}).find(
                ([,item])=>item.profile===profile&&item.sha256);
            return {
                profile,profile_sha256:entry.profile_sha256,updates:1000,
                training_stage:'full_multiplayer',
                ...(found?{import_checkpoint:found[0],
                    import_checkpoint_sha256:found[1].sha256}:{}),
            };
        }
        return {};
    }
    function syncTinyBrainsEditor(parameters) {
        if(project!=='tinybrains')return;
        const selection=parameters.profile&&parameters.profile_sha256
            ?parameters.profile+':'+parameters.profile_sha256:null;
        if(selection&&[...tinyBrainsSelect.options].some(option=>option.value===selection))
            tinyBrainsSelect.value=selection;
        tinyBrainsUpdates.value=parameters.updates??1000;
        tinyBrainsThreads.value=parameters.threads??'';
        tinyBrainsDevice.value=parameters.device||'';
        tinyBrainsStage.value=parameters.training_stage||'full_multiplayer';
        tinyBrainsCustomMaps.checked=Array.isArray(parameters.training_map_ids);
        displayTinyBrainsImports();
        const key=parameters.import_checkpoint&&parameters.import_checkpoint_sha256
            ?parameters.import_checkpoint+':'+parameters.import_checkpoint_sha256:null;
        if(key&&[...tinyBrainsImport.options].some(option=>option.value===key))
            tinyBrainsImport.value=key;
    }
    function refreshEvaluationCheckpointNotice() {
        const note=$('hub-evaluation-checkpoint-note');
        note.hidden=project==='bees';
        if(note.hidden)return;
        let parameters={};
        try {parameters=JSON.parse($('hub-config-json').value);}catch {}
        const cadence=Number($('hub-evaluation-frequency').value);
        const monitoring=$('hub-evaluation-mode').value==='monitor';
        if(project==='bees_native') {
            const saving=parameters.checkpoint_interval??
                designDefinition(parameters)?.entry.fields?.find(entry=>entry.key==='checkpoint_interval')?.default;
            note.textContent=Number.isSafeInteger(saving)&&saving>0
                ?'Bees saves a checkpoint every '+saving.toLocaleString()+' environment steps. '+
                    (monitoring&&Number.isSafeInteger(cadence)&&cadence>0
                        ?'Request an independent benchmark every '+cadence+
                            ' saved checkpoint(s), approximately '+(saving*cadence).toLocaleString()+
                            ' environment steps. Scheduled snapshots queue without blocking PPO. '
                        :'')+'Baseline and final evaluations are configured separately. Keep the evaluation seed fixed when comparing training runs.'
                :'Select a compatible Bees Design with a checkpoint interval.';
            return;
        }
        let saving=null,unit=project==='tinybrains'?'PPO updates':'rounds';
        if(project==='courier') {
            saving=parameters.checkpoint_rounds;
        }else if(project==='tinybrains') {
            const field=designDefinition(parameters)?.entry.fields?.find(entry=>
                entry.key==='training.checkpoint_every');
            saving=parameters.design_overrides?.['training.checkpoint_every']??
                field?.default;
        }
        if(!Number.isSafeInteger(saving)||saving<1) {
            note.textContent='Checkpoint saving interval is not available from the selected '+
                'approved trainer. An evaluation schedule cannot create model checkpoints.';
            return;
        }
        const gap=monitoring&&Number.isSafeInteger(cadence)&&cadence>0;
        note.textContent='Training saves a checkpoint every '+saving+' '+unit+
            ' (change '+(project==='tinybrains'
                ?'Design → Training hyperparameters':'Design → Run settings')+
            ' for future runs).'+
            (gap?' Independent evaluation requests at least '+cadence+' '+unit+
                ' between completed checkpoint evaluations.':'')+
            (gap&&cadence<saving
                ?' WARNING: evaluation frequency is shorter than checkpoint saving; '+
                    'the evaluator cannot observe unsaved model versions.':'')+
            ' Polling, evaluation duration and receipt archival can further reduce the observed frequency.'+
            ' Running jobs retain their frozen checkpoint interval.';
    }
    $('hub-evaluation-frequency').addEventListener('input',refreshEvaluationCheckpointNotice);
    const beesFlag=field=>'--rl-'+field.key.slice('environment_args.'.length).replaceAll('_','-');
    function beesArgumentValue(parameters,field) {
        const args=parameters.environment_args||[];
        const flag=beesFlag(field);
        const find=name=>args.find(arg=>arg.split('=')[0].toLowerCase()===name);
        const existing=find(flag)||
            (['--rl-map-size-min','--rl-map-size-max'].includes(flag)?find('--rl-map-size'):
            ['--rl-ships-per-side-min','--rl-ships-per-side-max'].includes(flag)?find('--rl-ships-per-side'):
            ['--rl-collision-asteroid-spawn-seconds-min','--rl-collision-asteroid-spawn-seconds-max'].includes(flag)?
                find('--rl-collision-asteroid-spawn-seconds'):null);
        if(!existing)return field.default;
        const index=existing.indexOf('=');
        const raw=index<0?'true':existing.slice(index+1);
        if(field.type==='boolean')return ['true','on','yes','1'].includes(raw.toLowerCase());
        if(field.type==='enum')return raw.toLowerCase();
        return Number(raw);
    }

    function readBeesCurriculumControls(parameters) {
        const panel=$('hub-design-curriculum').querySelector('[data-bees-curriculum]');
        if(!panel)return;
        const enabled=panel.querySelector('[data-curriculum-enabled]').checked;
        if(!enabled) {
            delete parameters.curriculum;
            return;
        }
        const rows=[...panel.querySelectorAll('[data-curriculum-stage]')];
        const fraction=Number(panel.querySelector('[data-curriculum-replay]').value)/100;
        if(!Number.isFinite(fraction)||fraction<0||fraction>=1)
            throw Error('Earlier-environment percentage must be between 0 and 100 (exclusive).');
        const stages=rows.map((row,i)=>{
            const name=row.querySelector('[data-stage-name]').value.trim();
            const steps=Number(row.querySelector('[data-stage-steps]').value);
            const environment_args=row.querySelector('[data-stage-overrides]').value
                .split('\n').map(x=>x.trim()).filter(Boolean);
            const replay_stages=[...row.querySelectorAll('[data-stage-replay]:checked')]
                .map(input=>Number(input.value));
            if(!name||!Number.isSafeInteger(steps)||steps<1000)
                throw Error('Stage '+(i+1)+' needs a name and at least 1,000 steps.');
            const ratioText=row.querySelector('[data-stage-latest-ratio]').value.trim();
            const ratio=Number(ratioText)/100;
            if(ratioText&&(!Number.isFinite(ratio)||ratio<0||ratio>1))
                throw Error('Stage '+(i+1)+' latest opponent probability must be between 0 and 100.');
            return {name,steps,environment_args,replay_stages,
                ...(ratioText?{self_play_latest_ratio:ratio}:{})};
        });
        const total=stages.reduce((n,stage)=>n+stage.steps,0);
        if(!Number.isSafeInteger(total)||total>100000000000)
            throw Error('Curriculum total exceeds 100 billion learning steps.');
        parameters.curriculum={schema_version:1,replay_fraction:fraction,stages};
        parameters.max_steps=total;
        const max=$('hub-design-training').querySelector('[data-design-key="max_steps"]');
        if(max)max.value=String(total);
        // This is a local preview of the inherited explicit Unity arguments.
        // The server performs authoritative validation of the resolved stages.
        const flag=arg=>arg.split('=')[0].toLowerCase();
        const inherited=new Map((parameters.environment_args||[]).map(arg=>[flag(arg),arg]));
        let start=0,latestRatio=parameters.hyperparameters?.self_play_latest_ratio;
        for(const [i,stage] of stages.entries()) {
            latestRatio=stage.self_play_latest_ratio??latestRatio;
            const changes=new Map(stage.environment_args.map(arg=>[flag(arg),arg]));
            if(changes.has('--rl-map-size')) {
                inherited.delete('--rl-map-size-min');
                inherited.delete('--rl-map-size-max');
            }
            if(changes.has('--rl-map-size-min')||changes.has('--rl-map-size-max'))
                inherited.delete('--rl-map-size');
            if(changes.has('--rl-ships-per-side')) {
                inherited.delete('--rl-ships-per-side-min');
                inherited.delete('--rl-ships-per-side-max');
            }
            if(changes.has('--rl-ships-per-side-min')||changes.has('--rl-ships-per-side-max'))
                inherited.delete('--rl-ships-per-side');
            const asteroidFixed='--rl-collision-asteroid-spawn-seconds';
            if(changes.has(asteroidFixed)){
                inherited.delete(asteroidFixed+'-min');
                inherited.delete(asteroidFixed+'-max');
            }
            if(changes.has(asteroidFixed+'-min')||changes.has(asteroidFixed+'-max'))
                inherited.delete(asteroidFixed);
            for(const [key,arg] of changes)inherited.set(key,arg);
            const end=start+stage.steps;
            rows[i].querySelector('[data-stage-preview]').textContent=
                'Steps '+start.toLocaleString()+'–'+end.toLocaleString()+
                ' · earlier-environment experience target '+(stage.replay_stages.length?fraction*100:0)+'%'+
                (latestRatio===undefined?'':' · current/current battles '+(100*latestRatio)+'%')+
                '\n'+([...inherited.values()].join('\n')||'(Unity defaults)');
            start=end;
        }
    }
    function renderBeesCurriculumEditor(parameters) {
        const panel=document.createElement('fieldset');
        panel.dataset.beesCurriculum='1';
        panel.className='hub-curriculum-editor';
        const legend=document.createElement('legend');
        legend.textContent='Curriculum';
        panel.append(legend);
        const toggle=document.createElement('label');
        toggle.className='hub-toggle-row';
        const enabled=document.createElement('input');
        enabled.type='checkbox';enabled.dataset.curriculumEnabled='1';
        enabled.checked=Boolean(parameters.curriculum);
        toggle.append(enabled,document.createTextNode(' Use a staged curriculum'));
        panel.append(toggle);
        const body=document.createElement('div');
        body.className='hub-curriculum-body';
        body.hidden=!enabled.checked;
        const notice=document.createElement('p');
        notice.className='muted';
        notice.textContent='Stage thresholds are fixed learning-step totals. New battles sample the active stage or designated earlier stages. The learner adjusts battle sampling probability to approach the fixed share of PPO learning experience; existing battles finish normally. Requires a current Unity build, isolated hybrid self-play collectors and full-team returns (gamma=lambda=1). Evaluations do not alter the schedule.';
        body.append(notice);
        const replayLabel=document.createElement('label');
        replayLabel.textContent='Earlier-environment learning experience target (%)';
        const replay=document.createElement('input');
        replay.type='number';replay.min='0';replay.max='99.99';
        replay.dataset.curriculumReplay='1';
        replay.value=String(designDisplayPercent(parameters.curriculum?.replay_fraction??0.2));
        bindDesignNumberStep(replay);
        replayLabel.append(replay);body.append(replayLabel);
        const stages=document.createElement('div');
        stages.className='hub-curriculum-stages';
        body.append(stages);
        function changed() {
            const max=$('hub-design-training').querySelector('[data-design-key="max_steps"]');
            if(max)max.disabled=enabled.checked;
            try{readDesignControls();feedback('hub-config-message','');}
            catch(error){feedback('hub-config-message',error.message);}
        }
        function renderStageReplay(row,index,selected) {
            row.querySelector('.hub-curriculum-replay')?.remove();
            if(index>1) {
                const replayTitle=document.createElement('div');
                replayTitle.textContent='Earlier stages to sample';
                const replayGroup=document.createElement('div');
                replayGroup.className='hub-curriculum-replay';
                const replayList=document.createElement('div');
                replayList.className='hub-toggle-list hub-curriculum-replay-list';
                replayList.setAttribute('role','group');
                replayList.setAttribute('aria-label','Earlier stages to sample for stage '+index);
                replayGroup.append(replayTitle,replayList);
                row.querySelector('.hub-curriculum-fields').after(replayGroup);
                for(let n=1;n<index;n++) {
                    const label=document.createElement('label'),check=document.createElement('input');
                    label.className='hub-toggle-row';
                    check.type='checkbox';check.dataset.stageReplay='1';check.value=String(n);
                    check.checked=selected.includes(n);
                    label.append(check,document.createTextNode(' Stage '+n));
                    replayList.append(label);check.addEventListener('change',changed);
                }
            }
        }
        function insertStageAfter(previous) {
            if(stages.children.length>=64) {
                feedback('hub-config-message','A curriculum can contain at most 64 stages.');
                return;
            }
            const rows=[...stages.children];
            const index=rows.indexOf(previous)+2;
            if(index<2)return;
            const names=new Set(rows.map(row=>row.querySelector('[data-stage-name]').value.trim()));
            let name='Stage '+index;
            for(let suffix=2;names.has(name);suffix++)name='Stage '+index+' (new '+suffix+')';
            const inserted=addStage({name,
                steps:Number(previous.querySelector('[data-stage-steps]').value)||100000,
                environment_args:[],replay_stages:Array.from({length:index-1},(_,i)=>i+1),
            },previous);
            if(!inserted)return;
            // Keep original rows and their unsaved field values. Shift only
            // the numeric replay references that target stages moved by insertion.
            for(let i=index-1;i<rows.length;i++) {
                const row=rows[i];
                const number=i+2;
                const selected=[...row.querySelectorAll('[data-stage-replay]:checked')]
                    .map(input=>Number(input.value))
                    .map(n=>n>=index?n+1:n);
                row.querySelector('legend').textContent='Stage '+number;
                renderStageReplay(row,number,selected);
                row.querySelector('[data-insert-stage]').setAttribute('aria-label',
                    'Insert stage after stage '+number);
            }
            changed();
            inserted.querySelector('[data-stage-name]').focus();
        }
        function addStage(stage,previous=null) {
            if(stages.children.length>=64)return null;
            const index=previous?[...stages.children].indexOf(previous)+2:stages.children.length+1;
            const row=document.createElement('fieldset');
            row.dataset.curriculumStage='1';
            const title=document.createElement('legend');
            title.textContent='Stage '+index;row.append(title);
            const fields=document.createElement('div');
            fields.className='hub-design-grid hub-curriculum-fields';
            row.append(fields);
            function field(labelText,element,attribute,value) {
                const label=document.createElement('label');label.textContent=labelText;
                element.dataset[attribute]='1';element.value=String(value);
                label.append(element);fields.append(label);
                element.addEventListener('change',changed);
                return element;
            }
            const name=document.createElement('input');name.type='text';name.maxLength=100;
            field('Name',name,'stageName',stage.name);
            const steps=document.createElement('input');steps.type='number';steps.min='1000';steps.step='1';
            field('Learning steps',steps,'stageSteps',stage.steps);
            const latest=document.createElement('input');latest.type='number';latest.min='0';latest.max='100';
            latest.placeholder='Inherit';
            field('Current/current battles (%) — blank inherits; base training ratio must be below 100% to enable history later',latest,
                'stageLatestRatio',stage.self_play_latest_ratio===undefined?'':designDisplayPercent(stage.self_play_latest_ratio));
            bindDesignNumberStep(latest);
            const args=document.createElement('textarea');
            args.rows=Math.max(8,Math.min(20,(stage.environment_args||[]).length+2));
            field('Environment overrides (only changed Unity options, one per line)',args,
                'stageOverrides',(stage.environment_args||[]).join('\n'));
            renderStageReplay(row,index,stage.replay_stages||[]);
            const details=document.createElement('details'),summary=document.createElement('summary');
            summary.textContent='Resolved environment and step range';
            const preview=document.createElement('pre');preview.dataset.stagePreview='1';
            preview.style.whiteSpace='pre-wrap';details.append(summary,preview);row.append(details);
            const insert=button('Insert stage after',()=>insertStageAfter(row));
            insert.dataset.insertStage='1';
            insert.setAttribute('aria-label','Insert stage after stage '+index);
            insert.title='Insert a new curriculum stage immediately after this one';
            const stageActions=document.createElement('div');
            stageActions.className='hub-controls';
            stageActions.append(insert);
            row.append(stageActions);
            if(previous)previous.after(row);
            else stages.append(row);
            return row;
        }
        const initialEnvironment=['--rl-ships-per-side=1','--rl-bee-ship-types=Wasp',
            '--rl-human-ship-types=Gunship','--rl-matchup-mode=sampled','--rl-map-size=24',
            '--rl-health-ratio=0.00001','--rl-episode-timeout=5','--rl-decision-period=5',
            '--rl-disable-movement=true','--rl-disable-agent-movement=true',
            '--rl-disable-opponent-movement=true','--rl-collision-asteroid-spawn-seconds=0',
            '--rl-static-obstacles=false','--rl-mining-asteroids=false','--rl-log-communications=false',
            '--rl-initial-engagement-distance=12'];
        for(const stage of parameters.curriculum?.stages||[
            {name:'Stationary Wasp / Gunship',steps:parameters.max_steps??100000,
                environment_args:initialEnvironment,self_play_latest_ratio:1},
        ])addStage(stage);
        const add=button('Add stage',()=>insertStageAfter(stages.lastElementChild));
        const remove=button('Remove last stage',()=>{
            if(stages.children.length>1){stages.lastElementChild.remove();changed();}
        });
        const actions=document.createElement('div');
        actions.className='hub-controls hub-curriculum-actions';
        actions.append(add,remove);
        body.append(actions);panel.append(body);
        enabled.addEventListener('change',()=>{body.hidden=!enabled.checked;changed();});
        replay.addEventListener('change',changed);
        $('hub-design-curriculum').append(panel);
        $('hub-design-curriculum').hidden=false;
        const max=$('hub-design-training').querySelector('[data-design-key="max_steps"]');
        if(max)max.disabled=enabled.checked;
        if(enabled.checked) {
            try{readBeesCurriculumControls({...parameters});}
            catch(error){feedback('hub-config-message',error.message);}
        }
    }
    function readDesignControls() {
        const controls=[...$('hub-design-editor').querySelectorAll('[data-design-key]')];
        const runControls=[...$('hub-design-run').querySelectorAll('[data-design-run]')];
        if(!controls.length&&!runControls.length)
            return JSON.parse($('hub-config-json').value);
        const parameters=JSON.parse($('hub-config-json').value);
        const choice=designDefinition(parameters);
        if(!choice)throw Error('Matching approved project defaults are unavailable. Reconnect the worker or edit Advanced JSON.');
        // Older, empty native drafts can be upgraded without discarding their
        // saved unknown fields or altering any explicit trusted identities.
        if(project==='bees_native') {
            for(const key of ['wan_actors','wan_actor_slots','wan_actor_capacity'])delete parameters[key];
            parameters.worker_sha256??=choice.entry.worker_sha256;
            parameters.trainer_sha256??=choice.entry.trainer_sha256;
            parameters.worker_payload_sha256??=choice.entry.worker_payload_sha256;
            if(choice.entry.wan_release_sha256)
                parameters.wan_release_sha256??=choice.entry.wan_release_sha256;
            parameters.runtime_version??=choice.entry.runtime_version;
            if(choice.entry.wan_key_fingerprint)
                parameters.wan_key_fingerprint??=choice.entry.wan_key_fingerprint;
        }
        if(project==='courier'&&!parameters.config_sha256)
            parameters.config_sha256=choice.entry.config_sha256;
        if(project==='tinybrains'&&!parameters.profile&&!parameters.profile_sha256) {
            parameters.profile=choice.profile;
            parameters.profile_sha256=choice.entry.profile_sha256;
            parameters.updates??=1000;
        }
        const overrides={...parameters.design_overrides};
        const beesEnv=new Map();
        const legacyEntropy=parameters.hyperparameters?.beta??
            choice.entry.fields.find(field=>field.key==='hyperparameters.beta')?.default;
        for(const field of choice.entry.fields) {
            if(project==='bees_native'&&['wan_actors','wan_actor_slots','wan_actor_capacity'].includes(field.key))continue;
            const input=controls.find(el=>el.dataset.designKey===field.key);
            if(!input)throw Error('Reload Design: a project parameter field is missing.');
            let value;
            if(field.type==='boolean')value=input.checked;
            else if(field.type==='enum') {
                value=input.value;
                if(!field.options.includes(value))
                    throw Error(field.label+' must use an approved option.');
            }else {
                if(!input.value.trim())throw Error(field.label+' requires a number.');
                value=Number(input.value);
                if(!Number.isFinite(value)||value<field.min||value>field.max||
                    field.type==='integer'&&!Number.isSafeInteger(value))
                    throw Error(field.label+' must be within the approved range.');
            }
            if(project==='bees_native') {
                if(field.key.startsWith('environment_args.')) {
                    beesEnv.set(beesFlag(field),{value,field});
                }else if(field.key.startsWith('hyperparameters.')) {
                    const name=field.key.slice('hyperparameters.'.length);
                    if(!parameters.hyperparameters)parameters.hyperparameters={};
                    if(name.startsWith('beta_')) {
                        // New designs explicitly pin all five defaults; old
                        // scalar-only designs keep their actual fallback unless edited.
                        if(Object.hasOwn(parameters.hyperparameters,name)||value!==legacyEntropy)
                            parameters.hyperparameters[name]=value;
                    }else if(value===field.default)delete parameters.hyperparameters[name];
                    else parameters.hyperparameters[name]=value;
                }else parameters[field.key]=value;
            }else if(value===field.default)delete overrides[field.key];
            else overrides[field.key]=value;
        }
        if(project==='bees_native'&&beesEnv.size) {
            const previous=parameters.environment_args||[];
            const fixed='--rl-map-size',lo='--rl-map-size-min',hi='--rl-map-size-max';
            const shipFixed='--rl-ships-per-side',shipLo='--rl-ships-per-side-min',shipHi='--rl-ships-per-side-max';
            const hasShipRange=beesEnv.has(shipLo)&&beesEnv.has(shipHi);
            const asteroidFixed='--rl-collision-asteroid-spawn-seconds',asteroidLo=asteroidFixed+'-min',asteroidHi=asteroidFixed+'-max';
            const hasAsteroidRange=beesEnv.has(asteroidLo)&&beesEnv.has(asteroidHi);
            const existing=new Set(previous.map(arg=>arg.split('=')[0].toLowerCase()));
            const args=previous.filter(arg=>{
                const flag=arg.split('=')[0].toLowerCase();
                return !beesEnv.has(flag)&&flag!==fixed&&(!hasShipRange||flag!==shipFixed)&&
                    (!hasAsteroidRange||flag!==asteroidFixed);
            });
            for(const [flag,{value,field}] of beesEnv) {
                if(flag===lo||flag===hi||hasShipRange&&(flag===shipLo||flag===shipHi)||
                    hasAsteroidRange&&(flag===asteroidLo||flag===asteroidHi))continue;
                if(value!==field.default||existing.has(flag))args.push(flag+'='+String(value));
            }
            const min=beesEnv.get(lo)?.value,max=beesEnv.get(hi)?.value;
            if(min!==undefined&&max!==undefined) {
                if(min>max)throw Error('Minimum map size cannot exceed maximum map size.');
                if(min!==max)args.push(lo+'='+min,hi+'='+max);
                else if(min!==30||existing.has(fixed)||existing.has(lo)||existing.has(hi))
                    args.push(fixed+'='+min);
            }
            if(hasShipRange) {
                const min=beesEnv.get(shipLo).value,max=beesEnv.get(shipHi).value;
                if(min>max)throw Error('Minimum ships per side cannot exceed maximum.');
                if(min!==max)args.push(shipLo+'='+min,shipHi+'='+max);
                else if(min!==1||existing.has(shipFixed)||existing.has(shipLo)||existing.has(shipHi))
                    args.push(shipFixed+'='+min);
            }
            if(hasAsteroidRange) {
                const min=beesEnv.get(asteroidLo).value,max=beesEnv.get(asteroidHi).value;
                if(min>max||min===0&&max!==0)
                    throw Error('Set ordered positive collision asteroid spawn intervals, or both zero to disable.');
                if(min!==max)args.push(asteroidLo+'='+min,asteroidHi+'='+max);
                else if(min!==0||existing.has(asteroidFixed)||existing.has(asteroidLo)||existing.has(asteroidHi))
                    args.push(asteroidFixed+'='+min);
            }
            for(const input of $('hub-design-editor').querySelectorAll('[data-bees-roster]')) {
                const flag=input.dataset.beesRoster;
                const index=args.findIndex(arg=>arg.split('=')[0].toLowerCase()===flag);
                if(index>=0)args.splice(index,1);
                const roster=input.value.trim();
                if(roster)args.push(flag+'='+roster);
            }
            parameters.environment_args=args;
        }
        if(project==='courier') {
            const effective=Object.fromEntries(choice.entry.fields.map(field=>[
                field.key,Object.hasOwn(overrides,field.key)
                    ?overrides[field.key]:field.default,
            ]));
            if(effective.colony&&effective.competitive)
                throw Error('Choose individual competition or colony mode, not both.');
            if(effective.evolution&&!effective.colony)
                throw Error('Trait evolution requires colony mode.');
            if(effective.communication&&!effective.colony)
                throw Error('Communication requires colony mode.');
            if(effective.speed_enabled&&!(
                effective.colony&&effective.evolution&&effective.communication))
                throw Error('Speed requires colony, evolution and communication.');
            if(effective.food_spawn_mode==='patches'&&!effective.colony)
                throw Error('Food patches require colony mode.');
            if(!effective.evolution&&effective.food_tile_capacity!==1)
                throw Error('Multiple food items per tile require evolution.');
            if(effective.initial_energy>effective.max_energy)
                throw Error('Initial energy cannot exceed maximum energy.');
        }
        if(project==='tinybrains') {
            const stage=tinyBrainsStage.value;
            if(!['basic_tiny','tiny_two_player','small_two_player',
                'all_two_player','full_multiplayer'].includes(stage))
                throw Error('Select an approved TinyBrains map stage.');
            parameters.training_stage=stage;
            if(tinyBrainsCustomMaps.checked) {
                const allowed=choice.entry.map_catalog||[];
                const selection=[...tinyBrainsMapSelect.selectedOptions]
                    .map(option=>option.value);
                if(!allowed.length||selection.length<1||
                    selection.length>allowed.length||
                    new Set(selection).size!==selection.length||
                    selection.some(id=>!allowed.some(map=>map.id===id)))
                    throw Error('Choose one or more verified training maps from the approved list.');
                parameters.training_map_ids=selection;
            }else delete parameters.training_map_ids;
            const available=choice.entry.opponent_catalog||[];
            if(available.length) {
                const absent=(parameters.training_opponent_ids||[])
                    .filter(id=>!available.some(row=>row.id===id));
                if(absent.length)
                    throw Error('Saved training opponent(s) are not currently verified on this worker: '+
                        absent.join(', ')+'. Restore their frozen models before editing the Design.');
                const chosen=[...tinyBrainsOpponentFields.querySelectorAll('input[data-training-opponent]')]
                    .filter(input=>input.checked).map(input=>input.value);
                if(!chosen.length||chosen.length>16||
                    chosen.some(id=>!available.some(row=>row.id===id)))
                    throw Error('Choose at least one installed, verified training opponent.');
                parameters.training_opponent_ids=chosen;
                // Pins are re-derived by the Hub, never authored by the UI.
                delete parameters.training_opponent_pins;
            }
        }
        for(const input of runControls) {
            const key=input.dataset.designRun;
            if(input.type==='checkbox') {
                if(input.checked)parameters[key]=true;
                else delete parameters[key];
                continue;
            }
            if(!input.value.trim()) {
                if(key==='workers')delete parameters.workers;
                else throw Error(key.replace(/_/g,' ')+' requires a whole number.');
                continue;
            }
            const value=Number(input.value);
            if(!Number.isSafeInteger(value)||value<Number(input.min)||
                value>Number(input.max))
                throw Error(key.replace(/_/g,' ')+' is outside its approved limits.');
            parameters[key]=value;
        }
        if(project==='bees_native') {
            readBeesCurriculumControls(parameters);
            if(parameters.curriculum_training_opponents>0)delete parameters.historical_opponents;
            if(parameters.evaluation_profile!=='design-v1'){
                delete parameters.evaluation_definition;
                delete parameters.curriculum_evaluation_opponents;
            }
            const effective=Object.fromEntries(choice.entry.fields.filter(f=>
                f.key.startsWith('hyperparameters.')).map(f=>[
                    f.key.slice('hyperparameters.'.length),
                    parameters.hyperparameters?.[f.key.slice('hyperparameters.'.length)]??f.default,
                ]));
            if(effective.buffer_size<effective.batch_size||
                effective.buffer_size%effective.batch_size!==0)
                throw Error('PPO buffer size must be a positive multiple of minibatch size.');
            delete parameters.design_overrides;
            delete parameters.design_source_sha256;
            delete parameters.training_schema_sha256;
        }else if(Object.keys(overrides).length) {
            parameters.design_overrides=overrides;
            if(project==='tinybrains')
                parameters.design_source_sha256=choice.machine.design_catalog.tinybrains.source_sha256;
            if(project==='courier'&&Object.keys(overrides).some(key=>key.startsWith('training.')))
                parameters.training_schema_sha256=choice.entry.training_schema_sha256;
            else delete parameters.training_schema_sha256;
        }else {
            delete parameters.design_overrides;
            delete parameters.design_source_sha256;
            delete parameters.training_schema_sha256;
        }
        $('hub-config-json').value=JSON.stringify(parameters,null,2);
        // The structured controls already show these values. A later state
        // heartbeat must not rebuild them merely because the JSON changed.
        renderedDesignSignature=designEditorSignature(parameters,choice);
        refreshEvaluationCheckpointNotice();
        return parameters;
    }
    let renderedDesignSignature=null;
    function designEditorSignature(parameters,chosen) {
        return JSON.stringify({project,parameters,
            machine:chosen?.machine?.id||null,
            fields:chosen?.entry?.fields||null,
            map_catalog:chosen?.entry?.map_catalog||null,
            opponent_catalog:chosen?.entry?.opponent_catalog||null,
            config_sha256:chosen?.entry?.config_sha256||null,
            worker_sha256:chosen?.entry?.worker_sha256||null,
            worker_payload_sha256:chosen?.entry?.worker_payload_sha256||null,
            wan_release_sha256:chosen?.entry?.wan_release_sha256||null,
            trainer_sha256:chosen?.entry?.trainer_sha256||null,
            runtime_version:chosen?.entry?.runtime_version||null,
            wan_key_fingerprint:chosen?.entry?.wan_key_fingerprint||null,
            profile_sha256:chosen?.entry?.profile_sha256||null,
            training_schema_sha256:chosen?.entry?.training_schema_sha256||null,
            source_sha256:chosen?.machine?.design_catalog?.tinybrains?.source_sha256||null});
    }
    // Match the field's valid decimal precision without disabling native spinners.
    function designNumberStep(field,value) {
        if(field.type==='integer')return '1';
        const precision=n=>{
            const [mantissa,exponent='0']=String(n).toLowerCase().split('e');
            return Math.max(0,(mantissa.split('.')[1]||'').length-Number(exponent));
        };
        const minimumDigits=field.max<=1?2:1;
        const digits=Math.max(minimumDigits,precision(field.min),
            precision(field.default),precision(value));
        return String(10**-Math.min(100,digits));
    }
    // Suppress multiplication artifacts only when reading the displayed
    // percentage back preserves the exact stored ratio.
    function designDisplayPercent(ratio) {
        const raw=100*ratio;
        const rounded=Number(raw.toPrecision(15));
        return rounded/100===ratio?rounded:raw;
    }
    function bindDesignNumberStep(input,field={
        type:'number',min:Number(input.min||0),max:Number(input.max||Infinity),
        default:Number(input.placeholder)||0,
    }) {
        const update=()=>{input.step=designNumberStep(field,input.value);};
        update();
        if(field.type!=='integer') {
            input.addEventListener('input',update);
            input.addEventListener('focus',update);
        }
        return update;
    }
    function renderDesignEditor(force=false) {
        let parameters;
        try {parameters=JSON.parse($('hub-config-json').value);}
        catch {return;}
        const chosen=designDefinition(parameters);
        refreshEvaluationCheckpointNotice();
        const signature=designEditorSignature(parameters,chosen);
        // Availability and rebinding depend on the current advertised
        // release, even when the draft has no matching worker at all.
        // Refresh these independently of the editable controls' cache.
        const rebind=$('hub-design-bees-rebind');
        const currentBees=project==='bees_native'?designDefinition():null;
        // Keep the release selector visible even when the new worker is
        // waiting for idle activation. Never substitute unverified pins.
        rebind.hidden=project!=='bees_native';
        rebind.disabled=!currentBees;
        rebind.textContent=currentBees
            ?'Use current Unity build on '+currentBees.machine.id
            :'Use current Unity build';
        let beesUnavailable='';
        if(project==='bees_native'&&!currentBees) {
            const candidates=(state?.machines||[]).filter(machine=>
                machine.installed_projects?.includes('bees_native')||
                machine.design_catalog?.bees_native);
            beesUnavailable=candidates.map(machine=>{
                const entry=machine.design_catalog?.bees_native;
                let reason;
                if(machine.status!=='connected')reason='worker '+machine.status;
                else if(machine.local_executor_enabled!==true)reason='native execution unavailable';
                else if(!machine.installed_projects?.includes('bees_native')||!entry)
                    reason='no trusted Bees Design adapter advertised';
                else if(entry.activation_status==='pending')
                    reason='selected Unity build awaiting safe idle activation';
                else if(entry.activation_status==='failed')
                    reason='Unity activation failed: '+(entry.activation_issue||'inspect agent');
                else if(![2,3].includes(entry.native_job_protocol))
                    reason='incompatible native job protocol';
                else reason='Unity build unavailable for Design';
                return machine.id+': '+reason;
            }).join(' · ')||'No connected worker advertises a Bees native Design adapter.';
        }
        rebind.title=beesUnavailable||
            'Update this draft to the currently approved Unity worker and trainer without changing training settings.';
        $('hub-design-availability').textContent=project==='bees'||chosen?'':(
            currentBees
                ?'This Design pins runtime '+String(parameters.runtime_version||'unassigned').slice(0,12)+
                    '; '+currentBees.machine.id+' advertises '+currentBees.entry.runtime_version.slice(0,12)+
                    '. Use the current Unity build to refresh its release pins without changing training settings.'
                :project==='bees_native'
                    ?beesUnavailable+'. Existing drafts remain preserved; the build selector becomes enabled once a compatible release is active.'
                    :['courier','tinybrains'].includes(project)
                        ?'Editable project defaults require a connected worker with a trusted, compatible Design-capable adapter. Existing drafts remain preserved; Advanced JSON can be viewed without a worker.'
                        :'This project has no installed Design schema.');
        // Dynamic worker metadata is not a reason to reconstruct a user's
        // Design form, which could destroy an unfinished field edit.
        if(!force&&(
            signature===renderedDesignSignature||
            $('hub-design-editor').contains(document.activeElement)))return;
        renderedDesignSignature=signature;
        const editor=$('hub-design-editor');
        editor.hidden=!chosen;
        $('hub-design-training').replaceChildren();
        $('hub-design-environment').replaceChildren();
        $('hub-design-curriculum').replaceChildren();
        $('hub-design-curriculum').hidden=true;
        $('hub-design-run').replaceChildren();
        if(!chosen)return;
        const {entry,machine}=chosen;
        $('hub-design-run-panel').hidden=project!=='courier';
        if(project==='tinybrains') {
            // Map selection changes the simulated environment, not the CPU/GPU
            // allocation. One form owns it and freezes it with the Design.
            tinyBrainsStage.value=parameters.training_stage||'full_multiplayer';
            const mapLabel=document.createElement('label');
            mapLabel.append(document.createTextNode('Training map coverage'),tinyBrainsStage);
            const mapHint=document.createElement('small');
            mapHint.textContent='Maps and 2/4/6 player counts are frozen with this Design, independent of GPU and CPU budgets.';
            mapLabel.append(mapHint);
            $('hub-design-environment').append(mapLabel);
            const catalogue=entry.map_catalog||[];
            const manual=document.createElement('label');
            manual.className='hub-toggle-row';
            tinyBrainsCustomMaps.checked=Array.isArray(parameters.training_map_ids);
            tinyBrainsCustomMaps.disabled=!catalogue.length;
            manual.append(tinyBrainsCustomMaps,
                document.createTextNode(' Select individual training maps'));
            const customLabel=document.createElement('label');
            customLabel.textContent='Approved training boards (2-, 4- and 6-player)';
            tinyBrainsMapSelect.replaceChildren(...catalogue.map(map=>
                new Option(map.id+' · '+map.players+' players',map.id)));
            const selected=new Set(parameters.training_map_ids||[]);
            for(const option of tinyBrainsMapSelect.options)
                option.selected=selected.has(option.value);
            tinyBrainsMapSelect.disabled=!tinyBrainsCustomMaps.checked;
            customLabel.append(tinyBrainsMapSelect);
            const note=document.createElement('small');
            note.textContent='Use Ctrl/Cmd-click to choose multiple. This subset is frozen in the training environment, not in CPU/GPU allocation. The selected stage must contain all chosen boards.';
            customLabel.append(note);
            customLabel.hidden=!catalogue.length;
            $('hub-design-environment').append(manual,customLabel);
            const roster=document.createElement('fieldset');
            const legend=document.createElement('legend');
            legend.textContent='Training opponents';
            roster.append(legend);
            tinyBrainsOpponentFields.replaceChildren();
            const available=entry.opponent_catalog||[];
            const selectedOpponents=new Set(parameters.training_opponent_ids||
                ['frozen','current']);
            for(const row of available) {
                const label=document.createElement('label');
                label.className='hub-toggle-row';
                const input=document.createElement('input');
                input.type='checkbox';
                input.dataset.trainingOpponent='1';
                input.value=row.id;
                input.checked=selectedOpponents.has(row.id);
                input.addEventListener('change',()=>{
                    try{readDesignControls();feedback('hub-config-message','');}
                    catch(error){feedback('hub-config-message',error.message);}
                });
                label.append(input,document.createTextNode(' '+row.label));
                tinyBrainsOpponentFields.append(label);
            }
            roster.append(tinyBrainsOpponentFields);
            const hint=document.createElement('small');
            hint.textContent='Opponent IDs and model hashes are frozen with the saved training Design. Current and adaptive frozen snapshots are training-only choices; named networks can also be inherited by independent evaluations.';
            roster.append(hint);
            $('hub-design-environment').append(roster);
        }
        if(project==='courier') {
            const instructions=document.createElement('p');
            instructions.className='muted hub-design-note';
            instructions.textContent='Optional simulation modes follow connected worker defaults. Colony mode enables shared food, feeding, births and combat. Evolution and communication require colonies; speed requires both. Food patches require colonies. Switching neural observation/action modes needs a fresh lineage, not an incompatible checkpoint continuation.';
            $('hub-design-environment').append(instructions);
        }
        if(project==='courier') {
            for(const [key,label,min,max,defaultValue] of [
                ['seed','Random seed',0,4294967295,42],
                ['workers','Concurrent environment workers (optional)',1,64,null],
                ['max_rounds','Maximum training rounds',0,10000000,1000],
                ['checkpoint_rounds','Checkpoint interval (rounds)',1,10000000,250],
            ]) {
                const wrapper=document.createElement('label');
                wrapper.textContent=label;
                const input=document.createElement('input');
                input.type='number';input.step='1';
                input.min=String(min);input.max=String(max);
                input.dataset.designRun=key;
                input.value=String(parameters[key]??(defaultValue??''));
                input.placeholder=key==='workers'?'Use allocated CPU parallelism':'';
                const hint=document.createElement('small');
                hint.textContent=defaultValue===null
                    ?'Optional. Omitting requires a worker with allocation-based CPU parallelism.'
                    :'New-draft default '+defaultValue;
                wrapper.append(input,hint);
                input.addEventListener('change',()=>{
                    try{readDesignControls();feedback('hub-config-message','');}
                    catch(error){feedback('hub-config-message',error.message);}
                });
                $('hub-design-run').append(wrapper);
            }
            const benchmarkLabel=document.createElement('label');
            const benchmark=document.createElement('input');
            benchmark.type='checkbox';
            benchmark.dataset.designRun='reporting_benchmarks';
            benchmark.checked=parameters.reporting_benchmarks===true;
            benchmarkLabel.className='hub-design-checkbox';
            const benchmarkText=document.createElement('span');
            benchmarkText.className='hub-design-checkbox-text';
            benchmarkText.textContent='Enable independent fixed and extended reporting benchmarks after champion promotions';
            benchmarkLabel.append(benchmark,benchmarkText);
            const benchmarkHint=document.createElement('small');
            benchmarkHint.textContent='Off by default. Adds fresh reporting evaluations after champion promotion; costs training time and does not change the survival reward.';
            benchmarkLabel.append(benchmarkHint);
            benchmark.addEventListener('change',()=>{
                try{readDesignControls();feedback('hub-config-message','');}
                catch(error){feedback('hub-config-message',error.message);}
            });
            $('hub-design-run').append(benchmarkLabel);
        }
        $('hub-design-source').textContent='Defaults from '+machine.id+
            ' · approved '+(project==='bees_native'?'Unity worker':project==='courier'?'environment':'profile')+
            ' '+(entry.worker_sha256||entry.config_sha256||entry.profile_sha256).slice(0,12)+
            '. Overrides are frozen in each saved draft and verified by the worker at Start.'+
            (project==='tinybrains'
                ?' These defaults come from the frozen source run specification. Unchanged settings continue with the imported optimizer checkpoint, which may have different current values.'
                :'');
        const designFieldValue=field=>{
            if(project!=='bees_native')
                return parameters.design_overrides?.[field.key]??field.default;
            if(field.key.startsWith('environment_args.'))return beesArgumentValue(parameters,field);
            if(field.key.startsWith('hyperparameters.beta_')) {
                const name=field.key.slice('hyperparameters.'.length);
                return parameters.hyperparameters?.[name]??parameters.hyperparameters?.beta??
                    entry.fields.find(item=>item.key==='hyperparameters.beta')?.default??field.default;
            }
            let value=parameters;
            for(const segment of field.key.split('.')) {
                if(value==null||!Object.hasOwn(value,segment))
                    return field.default;
                value=value[segment];
            }
            return value;
        };
        for(const field of entry.fields) {
            if(project==='bees_native'&&['wan_actors','wan_actor_slots','wan_actor_capacity'].includes(field.key))continue;
            const label=document.createElement('label');
            const input=document.createElement('input');
            input.dataset.designKey=field.key;
            label.className='hub-design-value';
            if(field.type==='boolean') {
                label.className='hub-design-checkbox';
                input.type='checkbox';
                input.checked=designFieldValue(field);
                const text=document.createElement('span');
                text.className='hub-design-checkbox-text';
                text.textContent=field.label;
                label.append(input,text);
            }else if(field.type==='enum') {
                label.append(document.createTextNode(field.label));
                const select=document.createElement('select');
                select.dataset.designKey=field.key;
                select.replaceChildren(...field.options.map(option=>new Option(option,option)));
                const current=designFieldValue(field);
                select.value=field.options.includes(current)?current:field.default;
                select.addEventListener('change',()=>{
                    try{readDesignControls();feedback('hub-config-message','');}
                    catch(error){feedback('hub-config-message',error.message);}
                });
                label.append(select);
                const hint=document.createElement('small');
                hint.textContent=field.key+' · default '+String(field.default);
                label.append(hint);
                $(field.section==='training'?'hub-design-training':
                    'hub-design-environment').append(label);
                continue;
            }else{
                label.append(document.createTextNode(field.label));
                input.type='number';
                input.min=String(field.min);input.max=String(field.max);
                input.value=String(designFieldValue(field));
                bindDesignNumberStep(input,field);
            }
            const hint=document.createElement('small');
            hint.textContent=field.key+' · default '+String(field.default)+
                (field.type==='boolean'?(field.default?' (on by default)':' (off by default)'):'');
            if(field.type==='boolean')label.append(hint);
            else label.append(input,hint);
            input.addEventListener('change',()=>{
                try{readDesignControls();feedback('hub-config-message','');}
                catch(error){feedback('hub-config-message',error.message);}
            });
            $(field.section==='training'?'hub-design-training':
                'hub-design-environment').append(label);
        }
        if(project==='bees_native'&&entry.fields.some(f=>f.key.startsWith('environment_args.'))) {
            for(const [flag,title,placeholder] of [
                ['--rl-bee-ship-types','Bee ship roster','Default: Wasp (fixed) or built-in sampled pool'],
                ['--rl-human-ship-types','Human ship roster','Default: Gunship (fixed) or built-in sampled pool'],
            ]) {
                const label=document.createElement('label');
                label.className='hub-design-value';
                label.textContent=title;
                const input=document.createElement('input');
                input.type='text';input.maxLength=192;input.placeholder=placeholder;
                input.dataset.beesRoster=flag;
                const arg=(parameters.environment_args||[]).find(value=>value.split('=')[0].toLowerCase()===flag);
                input.value=arg?.slice(arg.indexOf('=')+1)||'';
                input.addEventListener('change',()=>{
                    try{readDesignControls();feedback('hub-config-message','');}
                    catch(error){feedback('hub-config-message',error.message);}
                });
                const hint=document.createElement('small');
                hint.textContent='Comma-separated ship types. Leave blank for Unity defaults. In fixed mode use one type or one per ship; sampled mode chooses from a unique pool.';
                label.append(input,hint);
                $('hub-design-environment').append(label);
            }
        }
        if(project==='bees_native')renderBeesCurriculumEditor(parameters);
        for(const section of ['training','environment']) {
            const target=$('hub-design-'+section);
            const toggles=[...target.querySelectorAll(':scope > .hub-design-checkbox')];
            if(toggles.length) {
                const group=document.createElement('div');
                group.className='hub-design-checks';
                group.append(...toggles);
                target.append(group);
            }
            if(!target.children.length) {
                const note=document.createElement('p');
                note.className='muted';
                note.textContent=section==='training'
                    ?'This installed adapter has no independently editable hyperparameters. Its approved training profile remains pinned.'
                    :'This installed adapter has no independently editable simulation controls.';
                target.append(note);
            }
        }
        if(project==='tinybrains') {
            const note=document.createElement('p');
            note.className='muted hub-design-note';
            note.textContent='Persistent colony PPO uses training.colony_batch_size (default 16) for optimizer minibatches. The legacy training.batch_size is ignored. Training checkpoint interval controls when immutable model versions are available to independent evaluation; changes apply to future jobs.';
            $('hub-design-training').append(note);
            if(entry.fields.some(field=>field.key==='training.rollout_shard_actions')) {
                const rolloutNote=document.createElement('p');
                rolloutNote.className='muted hub-design-note';
                rolloutNote.textContent='PPO rollout decision target sets the total experience collected for an update (0 uses the profile). Async rollout shard decisions controls the target per independent collector shard before GAE (0 uses the previous automatic rule: min(8192, PPO target / 4), rounded down). This target must not exceed the PPO rollout target and requires remote rollout collection. Actual trajectory turns depend on concurrent games, colony populations and episode endings; compare the GAE trajectory metrics.';
                $('hub-design-training').append(rolloutNote);
            }
        }
    }
    $('hub-design-bees-rebind').addEventListener('click',()=>{
        try {
            if(project!=='bees_native')return;
            const choice=designDefinition();
            if(!choice)throw Error('No connected learner approves a current Unity worker.');
            const parameters=JSON.parse($('hub-config-json').value);
            const fields=['worker_sha256','trainer_sha256','runtime_version',
                'worker_payload_sha256','wan_release_sha256','wan_key_fingerprint'];
            for(const key of ['wan_actors','wan_actor_slots','wan_actor_capacity'])delete parameters[key];
            if(!confirm('Use the current Unity worker and trainer on '+choice.machine.id+
                '? Training settings are preserved. This only changes the draft; save it before creating new runs. Checkpoints from an incompatible older build cannot resume.'))return;
            for(const field of fields) {
                if(choice.entry[field]===undefined)delete parameters[field];
                else parameters[field]=choice.entry[field];
            }
            $('hub-config-json').value=JSON.stringify(parameters,null,2);
            renderDesignEditor(true);
            feedback('hub-config-message','Draft uses the current Unity build. Save as a new configuration or revise the existing draft.');
        }catch(error){feedback('hub-config-message',error.message);}
    });
    $('hub-design-reset').addEventListener('click',()=>{
        try {
            const parameters=JSON.parse($('hub-config-json').value);
            const chosen=designDefinition(parameters);
            if(!chosen)throw Error('No matching approved project defaults.');
            if(project==='bees_native') {
                $('hub-config-json').value=JSON.stringify(projectDefaultParameters(),null,2);
                renderDesignEditor(true);
                return;
            }
            delete parameters.design_overrides;
            delete parameters.design_source_sha256;
            delete parameters.training_schema_sha256;
            if(project==='courier') {
                parameters.seed=42;
                delete parameters.workers;
                parameters.max_rounds=1000;
                parameters.checkpoint_rounds=250;
                delete parameters.reporting_benchmarks;
            }
            $('hub-config-json').value=JSON.stringify(parameters,null,2);
            renderDesignEditor(true);
        }catch(error){feedback('hub-config-message',error.message);}
    });
    $('hub-config-json').addEventListener('change',()=>renderDesignEditor(true));
    function resetEditor() {
        if(designSaving)return false;
        editing=null;draftId=null;restoreDesign=null;
        $('hub-config-name').value='';
        $('hub-config-json').value=JSON.stringify(projectDefaultParameters(),null,2);
        tinyBrainsUpdates.value='1000';
        tinyBrainsThreads.value='';
        tinyBrainsDevice.value='';
        setEvaluationEditor(state?.projects.find(p=>p.id===project)
            ?.default_evaluation_monitor||null,true);
        syncTinyBrainsEditor(JSON.parse($('hub-config-json').value));
        renderDesignEditor(true);
        $('hub-config-save').textContent='Save draft';
        feedback('hub-config-message','');
        saveView();
        return true;
    }
    function learningSummary(job) {
        const live=job.live_execution;
        const p=live?.progress||job.final_progress;
        if(p?.source==='hub-metrics-v1') {
            // Sustained stage evidence is deliberately narrower than a CPU/GPU
            // hardware diagnosis; measured stage time alone cannot prove
            // device saturation or justify buying additional resources.
            const measured=p.metrics||{};
            const remoteWaitOwner=measured.pipeline_remote_wait_owner?.value;
            let remoteWaitHost=null;
            if(job.project_id==='tinybrains'&&
                job.distributed_rollout_managed===true&&
                Number.isSafeInteger(remoteWaitOwner)&&remoteWaitOwner>=1) {
                const learner=(state.machines||[]).find(
                    host=>host.id===job.assigned_machine_id);
                const endpoint=(job.frozen_parameters?.rollout_endpoints??
                    learner?.tinybrains_remote_rollout_endpoints)?.[
                    remoteWaitOwner-1];
                if(endpoint&&learner.tinybrains_remote_key_fingerprint) {
                    // The learner's ordered, approved endpoint identity must
                    // match exactly one originally assigned native worker.
                    // Do not guess a physical host from collector index alone.
                    const matching=(state.jobs||[]).filter(worker=>{
                        if(worker.project_id!=='tinybrains_rollout'||
                            worker.frozen_parameters?.learner_job_id!==job.id)
                            return false;
                        const host=(state.machines||[]).find(
                            machine=>machine.id===worker.assigned_machine_id);
                        const listener=host?.tinybrains_rollout_slots?.find(item=>
                            item.slot===worker.frozen_parameters?.listener_slot);
                        return (worker.rollout_endpoint||listener?.endpoint||
                            host?.tinybrains_rollout_endpoint)===endpoint&&
                            host.tinybrains_rollout_key_fingerprint===
                                learner.tinybrains_remote_key_fingerprint;
                    });
                    if(matching.length===1) {
                        const host=(state.machines||[]).find(
                            machine=>machine.id===matching[0].assigned_machine_id);
                        remoteWaitHost=host?.name||host?.id||null;
                    }
                }
            }
            const remoteWaitLabel=Number.isSafeInteger(remoteWaitOwner)&&
                remoteWaitOwner>=1&&remoteWaitOwner<=16
                ?' (Collector '+remoteWaitOwner+
                    (remoteWaitHost?' on '+remoteWaitHost:'')+')'
                :measured.pipeline_remote_wait_competing_collectors?.value===1
                    ?' (multiple similar collector completion times)'
                    :' (no stable collector owner)';
            const delay=measured.pipeline_remote_wait_dominant?.value===1
                ?'remote collector join wait'+remoteWaitLabel
                :measured.pipeline_merge_dominant?.value===1
                    ?'learner-side rollout merge':null;
            const stage=measured.pipeline_collection_dominant?.value===1
                ?'collection':measured.pipeline_optimization_dominant?.value===1
                    ?'optimization':null;
            const signal=delay
                ?' · Sustained collection delay: '+delay+' (not proof of hardware saturation)'
                :stage
                    ?' · Sustained longest stage: '+stage+' (not a hardware saturation claim)'
                    :measured.pipeline_timing_sample_count?.value>0
                        ?' · Bottleneck stage: insufficient sustained evidence'
                        :'';
            const connectPressure=job.project_id==='tinybrains'&&
                measured.pipeline_remote_connect_pressure?.value===1;
            const connectOwner=measured.pipeline_remote_connect_owner?.value;
            const connectSignal=connectPressure&&
                Number.isSafeInteger(connectOwner)&&connectOwner>=1&&connectOwner<=16
                ?' · Sustained remote TCP connection setup on Collector '+
                    connectOwner+' (not evidence of network saturation)'
                :'';
            const remotePrepSignal=measured.pipeline_remote_prep_pressure?.value===1
                ?' · Learner regularly still preparing remote rollouts after local collectors finish'
                :'';
            const dispatchOwner=measured.pipeline_collector_dispatch_owner?.value;
            const dispatchSignal=measured.pipeline_collector_dispatch_pressure?.value===1&&
                Number.isSafeInteger(dispatchOwner)&&dispatchOwner>=1&&dispatchOwner<=16
                ?' · Collector '+dispatchOwner+' regularly waits for learner dispatch'
                :'';
            const measuredWorkers=[];
            for(let i=0;i<9;i++) {
                for(const stageName of ['engine','observation','inference','opponent']) {
                    if(measured['collector_'+i+'_stage_'+stageName+
                            '_dominant']?.value===1)
                        measuredWorkers.push((i===0?'Learner':'Collector '+i)+
                            ': '+stageName);
                }
            }
            const workerSignal=measuredWorkers.length
                ?' · Sustained measured stage: '+measuredWorkers.slice(0,2).join('; ')+
                    (measuredWorkers.length>2
                        ?' (+'+(measuredWorkers.length-2)+' more)':'')+
                    ' (not hardware saturation)'
                :'';
            const enginePressure=[];
            for(let i=0;i<9;i++) {
                if(measured['collector_'+i+'_sim_straggler_pressure']?.value===1)
                    enginePressure.push((i===0?'Learner':'Collector '+i)+
                        ' waiting for slowest simulation');
                if(measured['collector_'+i+'_sim_dispatch_pressure']?.value===1)
                    enginePressure.push((i===0?'Learner':'Collector '+i)+
                        ' simulation dispatch queueing');
                if(measured['collector_'+i+'_record_encode_pressure']?.value===1)
                    enginePressure.push((i===0?'Learner':'Collector '+i)+
                        ' rollout record packing');
            }
            const enginePressureSignal=enginePressure.length
                ?' · Sustained simulation pressure: '+enginePressure.slice(0,2).join('; ')+
                    (enginePressure.length>2?' (+'+(enginePressure.length-2)+' more)':'')
                :'';
            const queueOwner=measured.training_sim_queue_ratio_owner?.value;
            const courierQueueSignal=job.project_id==='courier'&&
                measured.training_sim_queue_pressure?.value===1&&
                Number.isSafeInteger(queueOwner)&&queueOwner>=0&&queueOwner<64
                ?' · Sustained simulation shard backlog at PPO lineage '+queueOwner+
                    (measured.training_sim_cpu_underuse_evidence?.value===1
                        ?' with unused leased CPU capacity'
                        :' (not evidence of hardware saturation)')
                :'';
            const idleTailOwner=measured.training_sim_idle_tail_ratio_owner?.value;
            const courierImbalanceSignal=job.project_id==='courier'&&
                measured.training_sim_tail_skew_pressure?.value===1&&
                Number.isSafeInteger(idleTailOwner)&&idleTailOwner>=0&&idleTailOwner<64
                ?' · Sustained shard receipt tail skew at PPO lineage '+
                    idleTailOwner+' (may reflect shard imbalance or receipt overhead, not measured CPU idle%)'
                :'';
            const gpuFwdOwner=measured.training_gpu_forward_owner?.value;
            const sharedGpuFwdOwner=measured.training_shared_gpu_fwd_owner?.value;
            const tbLocalFwdOwner=measured.pipeline_local_gpu_fwd_owner?.value;
            const tbRemoteFwdOwner=measured.pipeline_remote_gpu_fwd_owner?.value;
            const tbGpuFwdSignal=job.project_id==='tinybrains'&&
                measured.pipeline_local_gpu_fwd_pressure?.value===1&&
                Number.isSafeInteger(tbLocalFwdOwner)&&tbLocalFwdOwner>=0&&
                tbLocalFwdOwner<=16
                ?' · Sustained exposed forward-stream work on local GPU collector '+
                    tbLocalFwdOwner+' (not proof of GPU hardware saturation)'
                :job.project_id==='tinybrains'&&
                    measured.pipeline_remote_gpu_fwd_pressure?.value===1&&
                    Number.isSafeInteger(tbRemoteFwdOwner)&&tbRemoteFwdOwner>=1&&
                    tbRemoteFwdOwner<=16
                    ?' · Sustained exposed forward-stream work on remote collector '+
                        tbRemoteFwdOwner+' (not proof of GPU hardware saturation)'
                    :'';
            const courierGpuFwdSignal=job.project_id==='courier'&&
                measured.training_gpu_forward_pressure?.value===1&&
                Number.isSafeInteger(gpuFwdOwner)&&gpuFwdOwner>=0&&gpuFwdOwner<64
                ?' · Sustained exposed GPU forward stream work at PPO lineage '+
                    gpuFwdOwner+' (not proof of GPU hardware saturation)'
                :job.project_id==='courier'&&
                    measured.training_shared_gpu_fwd_pressure?.value===1&&
                    Number.isSafeInteger(sharedGpuFwdOwner)&&
                    sharedGpuFwdOwner>=0&&sharedGpuFwdOwner<16
                    ?' · Sustained exposed GPU forward stream work at shared-policy collector '+
                        sharedGpuFwdOwner+' (not proof of GPU hardware saturation)'
                    :'';
            const resourceFlags=[
                ['pipeline_cpu_lease_pressure','CPU lease nearly occupied'],
                ['pipeline_cpu_throttle_pressure','CPU quota throttling'],
                ['pipeline_ram_lease_pressure','RAM lease nearly occupied'],
                ['pipeline_gpu_host_busy_pressure','allocated GPUs host-busy'],
                ['pipeline_gpu_mixed_host_evidence','allocated GPUs show mixed host activity'],
                ['pipeline_cpu_underuse_evidence','CPU lease underused during collection'],
                ['pipeline_gpu_idle_evidence','allocated GPUs host-idle during optimization']
            ].filter(([metric])=>measured[metric]?.value===1)
                .map(([,name])=>name);
            const resourceSignal=resourceFlags.length
                ?' · Sustained resource evidence: '+resourceFlags.slice(0,2).join('; ')+
                    (resourceFlags.length>2?' (+'+(resourceFlags.length-2)+' more)':'')+
                    ' (not proof of a causal hardware bottleneck)'
                :'';
            // Compact Monitor summaries should show the trainer's recorded
            // learning outcomes as well as steps; timing-only summaries
            // can misleadingly look like missing learning telemetry.
            const beesPreferred=['bee_win_rate','human_win_rate','bee_hit_rate','human_hit_rate','timeout_rate'];
            const preferred=[...(['bees_native','bees_rollout'].includes(job.project_id)?beesPreferred:[]),'selection_candidate_survival_score',
                'selection_incumbent_survival_score','selection_champion_promoted',
                'training_completed_matches','training_win_rate',
                'training_score_rate','training_mean_score_margin',
                'training_mean_score','loss','policy_loss','value_loss',
                'entropy','total_ppo_updates','ant_decisions_per_second',
                'update_wall_time','collection_seconds','optimization_seconds'];
            const priority=preferred.filter(key=>Object.hasOwn(p.metrics,key));
            const entries=[...priority.map(key=>[key,p.metrics[key]]),
                ...Object.entries(p.metrics).filter(([key])=>!priority.includes(key))];
            const values=entries.slice(0,5).map(
                ([key,measurement])=>key+' '+
                    (measurement.unit==='ratio'
                        ?(measurement.value*100).toFixed(1)+'%'
                        :measurement.value.toLocaleString()+' '+measurement.unit));
            const remaining=Math.max(0,Object.keys(p.metrics).length-values.length);
            return (job.project_id==='bees_rollout'?'Completed episodes ':'Steps ')+p.steps_completed.toLocaleString()+
                ' · '+values.join(' · ')+
                (remaining?' · +'+remaining+' more':'')+signal+workerSignal+
                enginePressureSignal+connectSignal+remotePrepSignal+dispatchSignal+
                courierQueueSignal+courierImbalanceSignal+courierGpuFwdSignal+
                tbGpuFwdSignal+resourceSignal+
                ' · Summary written '+new Date(p.source_modified_at).toLocaleString();
        }
        if(live?.progress_issue)
            return 'Local progress unavailable: '+live.progress_issue;
        return job.dispatch_id?'Awaiting trusted project summary':'—';
    }
    // The native evaluator always archives all validated measurements it
    // reports. These project-specific choices only prioritize chart series,
    // not receipt content, stopping, checkpoint selection or training.
    const evaluationChartOptions={
        bees_native:[['win_count','Wins'],['loss_count','Losses'],['draw_count','Draws'],
            ['timeout_count','Timeouts'],['match_count','Matches'],['timeout_rate','Timeout rate'],
            ...['bee','human'].flatMap(f=>['win_rate','win_count','loss_count','draw_count','timeout_count','match_count','timeout_rate'].map(m=>[f+'_'+m,(f==='bee'?'Bee':'Human')+' '+m.replaceAll('_',' ')]))],
        tinybrains:[
            ['score_rate','Draw-adjusted score'],
            ['win_count','Wins'],['loss_count','Losses'],['draw_count','Draws'],
        ],
        courier:[
            ['survival_rate','Survival rate'],
            ['mean_lifespan','Mean lifespan'],
            ['mean_survival_score','Mean survival score'],
            ['mean_deliveries','Mean deliveries'],
            ['total_deliveries','Total deliveries'],
            ['pickup_rate','Pickup rate'],
            ['mean_steps_per_delivery','Steps per delivery'],
            ['gross_energy_per_step','Energy per step'],
            ['mean_reward','Mean environment reward'],
            ['mean_feedings','Mean feedings'],
            ['mean_births','Mean births'],
        ],
    };
    function renderEvaluationChartOptions(preferences) {
        const selected=new Set(preferences===undefined
            ?project==='tinybrains'?['score_rate']
                :project==='courier'?['survival_rate']:project==='bees_native'?['loss_count','draw_count','timeout_count']:[]
            :preferences);
        const supported=evaluationChartOptions[project]||[];
        const names=new Set(supported.map(([name])=>name));
        // Preserve previously frozen preferences even if a newer adapter
        // version stops advertising a measurement. Editing a draft must not
        // silently erase its historical chart intentions.
        const choices=[...supported,...[...selected]
            .filter(name=>!names.has(name))
            .map(name=>[name,name+' (not in current project catalogue)'])];
        $('hub-evaluation-measurements').replaceChildren(
            ...choices.map(([name,label])=>{
                const field=document.createElement('label');
                const checkbox=document.createElement('input');
                checkbox.type='checkbox';
                checkbox.value=name;
                checkbox.checked=selected.has(name);
                field.append(checkbox,document.createTextNode(' '+label));
                return field;
            }));
    }
    function refreshEvaluationEditor() {
        const monitor=$('hub-evaluation-mode').value==='monitor';
        refreshEvaluationCheckpointNotice();
        $('hub-evaluation-measurements-panel').hidden=!monitor;
        const optionalStop=$('hub-evaluation-optional-stop');
        const hasStop=!monitor||optionalStop.checked;
        $('hub-evaluation-optional-stop-label').hidden=!monitor;
        optionalStop.disabled=!monitor;
        $('hub-evaluation-rate-label').hidden=!hasStop;
        $('hub-evaluation-rate').disabled=!hasStop;
        $('hub-evaluation-frequency-label').hidden=!monitor;
        $('hub-evaluation-frequency').disabled=!monitor;
        $('hub-evaluation-minutes-label').hidden=!monitor;
        $('hub-evaluation-minutes').disabled=!monitor;
        $('hub-evaluation-baseline-label').hidden=!monitor;
        $('hub-evaluation-final-label').hidden=!monitor;
        const regression=$('hub-evaluation-regression-enable');
        regression.disabled=!monitor;
        $('hub-evaluation-regression-enable-label').hidden=!monitor;
        const regressionActive=monitor&&regression.checked;
        $('hub-evaluation-regression-stop-label').hidden=!regressionActive;
        $('hub-evaluation-regression-stop').disabled=!regressionActive;
        for(const field of ['window','drop']) {
            const label=$('hub-evaluation-regression-'+field+'-label');
            label.hidden=!regressionActive;
            $('hub-evaluation-regression-'+field).disabled=!regressionActive;
        }
        for(const row of $('hub-evaluation-more-suites').children) {
            const label=row.querySelector('.hub-evaluation-extra-rate-label');
            label.hidden=!hasStop;
            label.querySelector('input').disabled=!hasStop;
            for(const selector of [
                '.hub-evaluation-extra-frequency-label',
                '.hub-evaluation-extra-minutes-label',
            ]) {
                const schedule=row.querySelector(selector);
                schedule.hidden=!monitor||hasStop;
                schedule.querySelector('input').disabled=!monitor||hasStop;
            }
        }
    }
    // The local evaluation library is server-owned and can publish an
    // immutable suite before the independently running agent refreshes its
    // advertisement. Preserve the distinction: authoring a monitoring policy
    // is allowed, but native Start still requires fresh agent approval.
    let savedLocalEvaluationSuites=new Map();
    let retiredLocalEvaluationSuites=new Set();
    let beesEvaluationWork=new Map(),beesEvaluationScheduleIssues=[];
    let beesEvaluationStatusReceived=false;
    let beesEvaluationStatusFresh=false,beesEvaluationInventoryAvailable=false;
    let beesEvaluationPage=0;
    const BEES_EVALUATIONS_PER_PAGE=5;
    let beesEvaluationMessage='',beesEvaluationBusy=false;
    const beesEvaluationExpanded=new Set();
    document.addEventListener('hub-local-services-status',event=>{
        const evaluationStatus=event.detail?.evaluators;
        beesEvaluationStatusFresh=Array.isArray(evaluationStatus?.bees_work);
        if(beesEvaluationStatusFresh) {
            beesEvaluationWork=new Map(evaluationStatus.bees_work.map(item=>[item.job_id,item]));
            beesEvaluationScheduleIssues=Array.isArray(evaluationStatus.automatic_schedule_issues?.bees_native)
                ?evaluationStatus.automatic_schedule_issues.bees_native:[];
            beesEvaluationStatusReceived=true;
            beesEvaluationInventoryAvailable=evaluationStatus.bees_inventory_available!==false;
        }
        if(project==='bees_native'&&state)renderBeesEvaluationManagement();
        retiredLocalEvaluationSuites=new Set(event.detail?.evaluators?.retired_suite_ids||[]);
        const library=event.detail?.evaluators?.custom_library;
        savedLocalEvaluationSuites=new Map(
            !Array.isArray(library?.templates)?[]:
                library.templates.filter(item=>
                    /^tinybrains_mix_[a-f0-9]{20}_v[1-9][0-9]*$/.test(
                        String(item.suite_id||''))&&
                    typeof item.name==='string'&&item.name.length<=80&&
                    Number.isSafeInteger(item.games)&&item.games>0)
                .map(item=>[item.suite_id,{
                    name:item.name,games:item.games
                }]));
        renderEvaluationSuiteChoices();
        if(tab==='compare')renderComparison();
    });
    document.addEventListener('hub-local-services-status-unavailable',()=>{
        beesEvaluationStatusFresh=false;
        if(project==='bees_native'&&state)renderBeesEvaluationManagement();
    });
    // The browser's datalist autocomplete is inconsistent across browsers.
    // Combine immutable locally saved suites with connected agent reports.
    function advertisedEvaluationSuites() {
        const suites=new Map();
        for(const machine of state?.machines||[]) {
            if(machine.status!=='connected')continue;
            for(const id of machine.evaluation_suites?.[project]||[]) {
                if(typeof id!=='string'||!id||
                    project==='tinybrains'&&retiredLocalEvaluationSuites.has(id))continue;
                if(!suites.has(id))suites.set(id,new Set());
                suites.get(id).add(machine.name||machine.id);
            }
        }
        return suites;
    }
    function evaluationSuiteLabel(id,machines) {
        const match=project==='tinybrains'
            ?/^tinybrains_(nano|micro)_tiny_v(\d+)$/.exec(id):null;
        const beesNames={bees_scripted_maps_v1:'Bees scripted benchmark — 4 cases',
            bees_scripted_coverage_v2:'Bees scripted coverage — 48 cases',
            bees_design_v1:'Bees saved Design and frozen opponents'};
        const name=match?match[1][0].toUpperCase()+match[1].slice(1)+
            ' · Tiny v'+match[2]+' — '+id:beesNames[id]||id;
        return name+(machines?.size?' ('+[...machines].join(', ')+')':'');
    }
    function fillEvaluationSuiteSelect(select,chosen=select.value,available=advertisedEvaluationSuites()) {
        const options=[new Option('Select an evaluation suite…','')];
        const ids=new Set([...available.keys(),
            ...(project==='tinybrains'?savedLocalEvaluationSuites.keys():[])]);
        if(project==='tinybrains')for(const id of retiredLocalEvaluationSuites)ids.delete(id);
        for(const id of [...ids].sort()) {
            const saved=project==='tinybrains'
                ?savedLocalEvaluationSuites.get(id):null;
            const advertised=available.has(id);
            const label=saved
                ?saved.name+' — '+id+(advertised
                    ?' ('+[...available.get(id)].join(', ')+')'
                    :' (saved locally; awaiting agent advertisement)')
                :evaluationSuiteLabel(id,available.get(id));
            options.push(new Option(label,id));
        }
        if(chosen&&!ids.has(chosen)) {
            // Existing drafts may refer to an offline/archived suite.
            // Never silently replace their frozen suite identities.
            options.push(new Option(chosen+(project==='tinybrains'&&retiredLocalEvaluationSuites.has(chosen)
                ?' (removed; restore the evaluation before use)'
                :' (saved in Design; not available in library or agent)'),chosen));
        }
        refreshSelectOptions(select,options);
        select.value=chosen||'';
    }
    function appendEvaluationSuite(rule={}) {
        const container=$('hub-evaluation-more-suites');
        if(container.children.length>=7)
            throw Error('A configuration supports at most eight independent evaluation suites.');
        const row=document.createElement('div');
        row.className='formgrid hub-evaluation-extra-suite';
        row.style.margin='10px 0';
        const field=(title,className,value,type='text')=>{
            const label=document.createElement('label');
            label.textContent=title;
            const suiteField=className==='hub-evaluation-extra-suite-id';
            const input=document.createElement(suiteField?'select':'input');
            input.className=className;
            if(suiteField)fillEvaluationSuiteSelect(input,String(value??''));
            else {
                input.type=type;
                input.value=String(value??'');
            }
            if(type==='number') {
                input.min=className==='hub-evaluation-extra-rate'?'0':'1';
                input.max=className==='hub-evaluation-extra-rate'?'1':
                    className==='hub-evaluation-extra-minutes'?'10080':'1000000';
                if(className==='hub-evaluation-extra-rate')bindDesignNumberStep(input);
                else input.step='1';
            }
            if(className==='hub-evaluation-extra-digest') {
                input.maxLength=64;
                input.pattern='[0-9a-f]{64}';
            }
            if(className==='hub-evaluation-extra-rate')
                label.className='hub-evaluation-extra-rate-label';
            label.append(input);
            row.append(label);
        };
        field('Approved evaluation suite','hub-evaluation-extra-suite-id',rule.suite_id);
        field('Suite SHA-256 (optional)','hub-evaluation-extra-digest',rule.suite_sha256);
        field('Minimum trials','hub-evaluation-extra-trials',rule.min_trials,'number');
        field('Every N updates (optional, overrides shared interval)',
            'hub-evaluation-extra-frequency',rule.every_n_checkpoints,'number');
        row.querySelector('.hub-evaluation-extra-frequency').parentElement
            .classList.add('hub-evaluation-extra-frequency-label');
        field('Minimum minutes between evaluations (optional, overrides shared spacing)',
            'hub-evaluation-extra-minutes',
            rule.min_minutes_between_evaluations,'number');
        row.querySelector('.hub-evaluation-extra-minutes').parentElement
            .classList.add('hub-evaluation-extra-minutes-label');
        field('Minimum success rate (Stop only)',
            'hub-evaluation-extra-rate',rule.min_success_rate,'number');
        const remove=document.createElement('button');
        remove.type='button';
        remove.textContent='Remove suite';
        remove.addEventListener('click',()=>row.remove());
        row.append(remove);
        container.append(row);
        refreshEvaluationEditor();
    }
    $('hub-evaluation-add-suite').addEventListener('click',()=>{
        try {appendEvaluationSuite();}
        catch(error){feedback('hub-config-message',error.message);}
    });
    function setEvaluationEditor(policy=null,monitor=policy==null,stopPolicy=null) {
        const multi=Array.isArray(policy?.all_of)?policy.all_of:null;
        const first=multi?.[0]||policy;
        const stopped=stopPolicy?.all_of||(stopPolicy?[stopPolicy]:[]);
        const stopBySuite=new Map(stopped.map(rule=>[rule.suite_id,rule]));
        $('hub-evaluation-mode').value=monitor?'monitor':'stop';
        $('hub-evaluation-optional-stop').checked=Boolean(monitor&&stopPolicy);
        fillEvaluationSuiteSelect($('hub-evaluation-suite'),first?.suite_id??'');
        $('hub-evaluation-digest').value=first?.suite_sha256??'';
        $('hub-evaluation-trials').value=first?.min_trials??'';
        $('hub-evaluation-rate').value=stopBySuite.get(first?.suite_id)
            ?.min_success_rate??first?.min_success_rate??'';
        syncEvaluationRateStep();
        $('hub-evaluation-frequency').value=String(policy?.every_n_checkpoints??10);
        $('hub-evaluation-minutes').value=String(
            policy?.min_minutes_between_evaluations??'');
        $('hub-evaluation-baseline').checked=policy?.include_baseline!==false;
        $('hub-evaluation-final').checked=policy?.include_final!==false;
        $('hub-evaluation-regression-enable').checked=Boolean(monitor&&policy?.regression_alert);
        $('hub-evaluation-regression-stop').checked=Boolean(monitor&&
            policy?.regression_alert?.stop_on_regression===true);
        $('hub-evaluation-regression-window').value=String(
            policy?.regression_alert?.window_checkpoints??3);
        $('hub-evaluation-regression-drop').value=String(
            policy?.regression_alert?.minimum_drop??0.15);
        syncRegressionDropStep();
        renderEvaluationChartOptions(policy?.preferred_metrics);
        // The ordinary editor exposes a shared schedule for its first
        // suite. An advanced policy can override that first suite too.
        // Keep the exact frozen suite list in the existing JSON editor
        // rather than silently changing inherited cadences on save.
        const firstHasOverride=Boolean(multi?.[0]&&
            (multi[0].every_n_checkpoints!==undefined||
             multi[0].min_minutes_between_evaluations!==undefined));
        $('hub-evaluation-more-suites').replaceChildren();
        $('hub-evaluation-all-of').value=firstHasOverride
            ?JSON.stringify(multi,null,2):'';
        if(firstHasOverride) {
            for(const id of ['hub-evaluation-suite','hub-evaluation-digest',
                'hub-evaluation-trials','hub-evaluation-rate'])
                $(id).value='';
            $('hub-evaluation-all-of').closest('details').open=true;
        }else {
            for(const rule of multi?.slice(1)||[])
                appendEvaluationSuite({...rule,min_success_rate:
                    stopBySuite.get(rule.suite_id)?.min_success_rate??rule.min_success_rate});
        }
        refreshEvaluationEditor();
    }
    $('hub-evaluation-mode').addEventListener('change',refreshEvaluationEditor);
    $('hub-evaluation-optional-stop').addEventListener('change',refreshEvaluationEditor);
    $('hub-evaluation-regression-enable').addEventListener('change',refreshEvaluationEditor);
    $('hub-evaluation-regression-stop').addEventListener('change',refreshEvaluationEditor);
    function evaluationFromEditor() {
        const monitor=$('hub-evaluation-mode').value==='monitor';
        const stop=!monitor||$('hub-evaluation-optional-stop').checked;
        const cadence=monitor?Number($('hub-evaluation-frequency').value):null;
        if(monitor&&(!Number.isSafeInteger(cadence)||cadence<1||cadence>1000000))
            throw Error('Evaluation update interval must be an integer from 1 to 1,000,000.');
        const timeEntry=monitor?$('hub-evaluation-minutes').value.trim():'';
        const minMinutes=timeEntry?Number(timeEntry):null;
        if(timeEntry&&(!Number.isSafeInteger(minMinutes)||
            minMinutes<1||minMinutes>10080))
            throw Error('Minimum evaluator spacing must be 1–10,080 minutes.');
        const rawRule=(suite,digest,trials,rate)=>{
            if(!suite&&!digest&&!trials&&!rate)return null;
            if(!suite||!trials||(stop&&(!rate||Number(rate)<=0)))
                throw Error('Each suite needs an ID and trial count; an optional Stop also needs a success rate.');
            return {suite_id:suite,min_trials:Number(trials),
                ...(digest?{suite_sha256:digest}:{}),
                ...(stop?{min_success_rate:Number(rate)}:{})};
        };
        const suite=$('hub-evaluation-suite').value.trim();
        const digest=$('hub-evaluation-digest').value.trim();
        const trials=$('hub-evaluation-trials').value;
        const rate=stop?$('hub-evaluation-rate').value:'';
        const extras=[...$('hub-evaluation-more-suites').children].map(row=>{
            const value=selector=>row.querySelector(selector).value.trim();
            const rule=rawRule(value('.hub-evaluation-extra-suite-id'),
                value('.hub-evaluation-extra-digest'),
                value('.hub-evaluation-extra-trials'),
                stop?value('.hub-evaluation-extra-rate'):'');
            if(!rule)throw Error('Complete or remove every additional evaluation suite.');
            const frequency=value('.hub-evaluation-extra-frequency');
            const minutes=value('.hub-evaluation-extra-minutes');
            if(frequency||minutes) {
                if(stop)throw Error('Per-suite update/time frequencies require monitoring without automatic Stop; coordinated stopping uses one shared schedule.');
                if(frequency) {
                    const count=Number(frequency);
                    if(!Number.isSafeInteger(count)||count<1||count>1000000)
                        throw Error('Each per-suite frequency must be 1–1,000,000 updates.');
                    rule.every_n_checkpoints=count;
                }
                if(minutes) {
                    const count=Number(minutes);
                    if(!Number.isSafeInteger(count)||count<1||count>10080)
                        throw Error('Each per-suite time spacing must be 1–10,080 minutes.');
                    rule.min_minutes_between_evaluations=count;
                }
            }
            return rule;
        });
        const allOf=$('hub-evaluation-all-of').value.trim();
        let policy=null;
        if(allOf) {
            if(suite||digest||trials||rate||extras.length)
                throw Error('Use either the individual suite fields or advanced JSON, not both.');
            policy={all_of:JSON.parse(allOf)};
            if(monitor&&!stop&&(!Array.isArray(policy.all_of)||
                policy.all_of.some(rule=>Object.hasOwn(rule,'min_success_rate'))))
                throw Error('Monitoring-only suites do not use success thresholds.');
            if(stop&&(!Array.isArray(policy.all_of)||
                policy.all_of.some(rule=>!Number.isFinite(rule.min_success_rate)||
                    rule.min_success_rate<=0||rule.min_success_rate>1)))
                throw Error('Every stopping suite needs a success-rate threshold between 0 and 1.');
            if(stop&&policy.all_of?.some(rule=>
                rule.every_n_checkpoints!==undefined||
                rule.min_minutes_between_evaluations!==undefined))
                throw Error('Per-suite update/time frequencies require monitoring only; automatic Stop requires same-checkpoint evaluation.');
        }else {
            const first=rawRule(suite,digest,trials,rate);
            if(!first&&extras.length)
                throw Error('Configure the first evaluation suite before adding others.');
            if(first)policy=extras.length?{all_of:[first,...extras]}:first;
        }
        if(project==='tinybrains'&&policy&&
            (policy.all_of||[policy]).some(rule=>retiredLocalEvaluationSuites.has(rule.suite_id)))
            throw Error('An evaluation suite was removed. Select a different suite or restore it from Evaluations.');
        if(!monitor)return {evaluation_monitor:null,evaluation_stop:policy};
        if(!policy)return {evaluation_monitor:null,evaluation_stop:null};
        const withoutThreshold=rule=>{
            const {min_success_rate,...monitorRule}=rule;
            return monitorRule;
        };
        const alertEnabled=$('hub-evaluation-regression-enable').checked;
        const regression=alertEnabled?{
            window_checkpoints:Number($('hub-evaluation-regression-window').value),
            minimum_drop:Number($('hub-evaluation-regression-drop').value),
            ...($('hub-evaluation-regression-stop').checked
                ?{stop_on_regression:true}:{}),
        }:null;
        if(regression&&(!Number.isSafeInteger(regression.window_checkpoints)||
            regression.window_checkpoints<2||regression.window_checkpoints>20||
            !Number.isFinite(regression.minimum_drop)||
            regression.minimum_drop<=0||regression.minimum_drop>1))
            throw Error('Regression detection needs 2–20 checkpoints in each window and a drop threshold in (0, 1].');
        if(regression?.stop_on_regression&&
            !$('hub-evaluation-final').checked)
            throw Error('Regression-based Stop requires final-checkpoint evaluation.');
        const options={
            preferred_metrics:[...$('hub-evaluation-measurements')
                .querySelectorAll('input:checked')].map(input=>input.value),
            ...(minMinutes?{min_minutes_between_evaluations:minMinutes}:{}),
            ...(regression?{regression_alert:regression}:{}),
            ...(!$('hub-evaluation-baseline').checked?{include_baseline:false}:{}),
            ...(!$('hub-evaluation-final').checked?{include_final:false}:{}),
        };
        const watched=policy.all_of
            ?{all_of:policy.all_of.map(withoutThreshold),every_n_checkpoints:cadence,...options}
            :{...withoutThreshold(policy),every_n_checkpoints:cadence,...options};
        return {evaluation_monitor:watched,evaluation_stop:stop?policy:null};
    }
    // Worker-advertised suite names are suggestions, not execution authority.
    // A disconnected worker must not erase a saved suite ID or its fingerprint.
    function renderEvaluationSuiteChoices() {
        const available=advertisedEvaluationSuites();
        fillEvaluationSuiteSelect($('hub-evaluation-suite'),
            $('hub-evaluation-suite').value,available);
        for(const row of $('hub-evaluation-more-suites').children) {
            const select=row.querySelector('.hub-evaluation-extra-suite-id');
            fillEvaluationSuiteSelect(select,select.value,available);
        }
        const running=state?.machines.filter(machine=>machine.status==='connected')
            .flatMap(machine=>(machine.evaluator_services||[])
                .filter(service=>service.project===project&&
                    (service.scheduler_state==='active'||
                     service.service_state==='running'))
                .map(service=>{
                    const cpu=Number.isSafeInteger(service.evaluator_cpus)
                        ?service.evaluator_cpus+' CPU':'CPU ceiling unreported';
                    const ram=Number.isSafeInteger(service.evaluator_ram_mb)
                        ?service.evaluator_ram_mb+' MiB RAM':'RAM ceiling unreported';
                    return (machine.name||machine.id)+': '+service.unit+
                        ' ('+cpu+'; '+ram+')';
                }))||[];
        const localPending=project==='tinybrains'
            ?[...savedLocalEvaluationSuites.keys()].filter(id=>!available.has(id)).length
            :0;
        $('hub-evaluation-available-suites').textContent=
            available.size+' agent-advertised suite(s)'+
            (localPending?' · '+localPending+' saved locally and awaiting agent advertisement':'')+
            '. '+(project==='bees_native'
                ?'Bees local independent benchmarks use separately reserved CPU capacity when supported by the frozen worker. Select the matching evaluation profile in Design. '
                :running.length
                ?'Observed evaluator services: '+running.slice(0,4).join('; ')+'. '
                :'No active evaluator scheduler confirmed for this project. ')+
            'You can select saved local suites now; native Start still requires a fresh agent advertisement of every selected suite. '+
            'Evaluator CPU/RAM ceilings and actual receipt compatibility are verified separately.';
        const defaults=state?.projects.find(p=>p.id===project)
            ?.default_evaluation_monitor;
        $('hub-evaluation-default-status').textContent=defaults
            ?'Project monitoring default saved. New configurations inherit it; existing configurations and jobs stay unchanged.'
            :'No project monitoring default saved. Existing configurations and jobs stay unchanged.';
    }
    async function saveEvaluationDefaults(clear) {
        const current=state?.projects.find(p=>p.id===project);
        if(!current||project==='bees')return;
        try {
            if(!clear&&$('hub-evaluation-mode').value!=='monitor')
                throw Error('Project defaults support monitoring only; switch evaluation mode to Monitor.');
            const configured=clear?null:evaluationFromEditor();
            if(configured?.evaluation_stop)
                throw Error('Project defaults save monitoring without a Stop target. Uncheck optional stopping.');
            const policy=configured?.evaluation_monitor||null;
            if(!clear&&!policy)
                throw Error('Choose at least one evaluation suite before saving project defaults.');
            if(!confirm(clear
                ?'Clear project monitoring defaults? Existing configurations and jobs stay unchanged.'
                :'Save these monitoring suites as defaults for new '+current.name+
                    ' configurations? Existing configurations and jobs stay unchanged.'))
                return;
            await action('hub/projects/evaluation-defaults',{
                project_id:project,expected_revision:current.evaluation_defaults_revision||0,
                evaluation_monitor:policy,
            });
            await reload();
            feedback('hub-evaluation-default-status',clear
                ?'Project evaluation defaults cleared.'
                :'Project monitoring defaults saved for new configurations.');
        }catch(error) {
            feedback('hub-evaluation-default-status',error.message);
        }
    }
    $('hub-evaluation-save-project-defaults').addEventListener('click',
        ()=>saveEvaluationDefaults(false));
    $('hub-evaluation-clear-project-defaults').addEventListener('click',
        ()=>saveEvaluationDefaults(true));

    // New jobs inherit a project-specific measurement priority, not a claim
    // that every candidate metric is available in every worker version.
    // Individual job choices remain editable without changing the project
    // defaults or previously frozen jobs.
    const defaultJobMetrics={
        tinybrains:[
            'training_score_rate','training_win_rate',
            'training_mean_score_margin','training_completed_matches',
            'food_gathered_exact','ant_decisions_per_second',
            'gae_trajectory_turns_mean','gae_trajectory_turns_p50',
            'gae_trajectory_turns_p90','gae_trajectory_terminal_fraction',
            'rollout_shard_decisions_mean',
            'total_ppo_updates','update_wall_time','job_cpu_cores',
            'host_gpu_busy_pct',
        ],
        courier:[
            'selection_candidate_mean_deliveries',
            'selection_candidate_pickup_rate',
            'selection_candidate_mean_steps_per_delivery',
            'selection_candidate_survival_rate',
            'selection_candidate_mean_lifespan',
            'selection_candidate_gross_energy_per_step',
            'training_recent_mean_completed_lifespan',
            'colony_window_deliveries','colony_window_feedings',
            'colony_window_births','colony_window_combat_deaths',
            'colony_window_colony_extinctions','colony_mean_population',
            'active_training_time','job_cpu_cores','host_cpu_busy_pct',
        ],
        bees_native:[
            'bee_win_rate','human_win_rate','draw_rate','timeout_rate',
            'bee_hit_rate','human_hit_rate',
            'bee_mean_shot_distance','human_mean_shot_distance','mean_episode_duration_seconds',
            'bee_mean_aim_error_deg','human_mean_aim_error_deg','training_completed_episodes',
            'mean_reward','mean_group_reward','mean_episode_steps',
            'self_play_elo','self_play_win_rate','policy_loss','value_loss','policy_entropy',
            'extrinsic_value_estimate','extrinsic_baseline_estimate',
            'training_steps_this_job','ppo_updates_this_job','environment_steps_per_second',
            'ppo_update_seconds','ppo_busy_fraction','job_cpu_cores','host_gpu_busy_pct',
        ],
        tinybrains_rollout:[
            'ant_decisions_per_second','engine_steps_per_second',
            'job_cpu_cores','host_cpu_busy_pct',
        ],
        other:['active_training_time','job_cpu_cores','job_memory_mb',
            'host_cpu_busy_pct'],
    };
    let metricDefaultsSaving=false;
    // Availability is adapter-driven. These are discoverable requests, not a
    // promise that every project provides every physical/game measurement.
    const knownLearningMetrics=[
        'training_completed_episodes',
        'training_episode_window',
        'bee_win_count',
        'bee_win_rate',
        'human_win_count',
        'human_win_rate',
        'draw_count',
        'draw_rate',
        'timeout_count',
        'timeout_rate',
        'mean_episode_duration_seconds',
        'bee_shots',
        'bee_shots_per_episode',
        'bee_hits',
        'bee_hit_sample_shots',
        'bee_hits_per_shot',
        'bee_hit_rate',
        'bee_completed_shots',
        'bee_missed_shots',
        'bee_near_misses',
        'bee_miss_rate',
        'bee_near_miss_rate',
        'bee_aim_samples',
        'bee_mean_aim_error_deg',
        'bee_aim_within_5_rate',
        'bee_turret_alignment_rate',
        'bee_mean_first_fire_distance',
        'bee_first_fire_distance_samples',
        'bee_mean_first_hit_distance',
        'bee_first_hit_distance_samples',
        'bee_mean_shot_distance',
        'bee_shot_distance_samples',
        'human_shots',
        'human_shots_per_episode',
        'human_hits',
        'human_hit_sample_shots',
        'human_hits_per_shot',
        'human_hit_rate',
        'human_completed_shots',
        'human_missed_shots',
        'human_near_misses',
        'human_miss_rate',
        'human_near_miss_rate',
        'human_aim_samples',
        'human_mean_aim_error_deg',
        'human_aim_within_5_rate',
        'human_turret_alignment_rate',
        'human_mean_first_fire_distance',
        'human_first_fire_distance_samples',
        'human_mean_first_hit_distance',
        'human_first_hit_distance_samples',
        'human_mean_shot_distance',
        'human_shot_distance_samples',
        'training_wins','training_losses','training_draws',
        'training_completed_matches','training_win_rate','training_score_rate',
        'training_mean_score','training_mean_score_margin',
        'training_scored_matches','training_opponent_margin_matches',
        'training_mean_match_turns','food_gathered_exact',
        'food_gathered_verified_matches',
        'food_disappearances_near_own_ant','visible_food_mean',
        'combat_kills_exact','combat_kills_verified_matches',
        'births_observed','deaths_observed',
        'population_mean','population_peak','combat_exposure_fraction',
        'selection_candidate_survival_score','selection_incumbent_survival_score',
        'selection_champion_promoted','selection_evaluation_round',
        'training_recent_mean_completed_lifespan','training_recent_deaths',
        'training_mean_active_age','training_oldest_active_age',
        'training_active_couriers','training_mean_active_colony_age',
        'training_active_colonies',
        'selection_candidate_survival_rate','selection_candidate_mean_lifespan',
        'selection_candidate_mean_deliveries','selection_candidate_pickup_rate',
        'selection_candidate_mean_steps_per_delivery',
        'selection_candidate_gross_energy_per_step',
        'selection_candidate_mean_feedings','selection_candidate_mean_births',
        'colony_window_rounds','colony_window_pickups','colony_window_deliveries',
        'colony_window_feedings','colony_window_births','colony_window_courier_deaths',
        'colony_window_energy_deaths','colony_window_combat_deaths',
        'colony_window_combat_encounters','colony_window_combat_rounds_won',
        'colony_window_combat_rounds_lost','colony_window_colony_extinctions',
        'colony_window_opponent_extinctions',
        'colony_window_contested_pickup_attempts','colony_window_opponent_contests_won',
        'colony_window_feeding_opportunities','colony_window_feeding_stay_choices',
        'colony_window_messages_written','colony_window_stat_mutations',
        'colony_window_speed_tiles_travelled',
        'colony_window_patch_food_offered','colony_window_patch_food_placed',
        'colony_patch_supply_fraction','colony_mean_population',
        'colony_feedings_per_1000_courier_ticks','colony_births_per_1000_colony_ticks',
        'colony_feeding_stay_fraction','colony_mean_energy_gained',
        'colony_mean_food_storage_ticks','colony_teammate_food_fraction',
        'colony_mean_colony_age_at_birth','colony_mean_courier_age_at_death',
        'colony_mean_requested_distance',
        'benchmark_round','benchmark_survival_rate','benchmark_mean_lifespan',
        'benchmark_mean_deliveries','benchmark_pickup_rate',
        'benchmark_mean_steps_per_delivery','benchmark_gross_energy_per_step',
        'benchmark_mean_feedings','benchmark_mean_births',
        'terminal_rewards','episodes_ended','loss','policy_loss',
        'value_loss','baseline_loss','entropy','local_elo','mean_reward',
        'mean_group_reward','mean_episode_steps','self_play_elo','self_play_win_rate',
        'policy_entropy','extrinsic_value_estimate','extrinsic_baseline_estimate',
        'evaluation_win_rate','evaluation_score_rate','evaluation_timeout_rate'];
    // Use the same semantic families in Train and Compare. Adapter catalogs
    // and recorded data still determine availability; categories do not.
    function metricCategory(key, other) {
        const name=key.startsWith('group_')?key.slice(6):key;
        if(knownLearningMetrics.includes(key)||knownLearningMetrics.includes(name)||
            /^(?:bee_|human_|eval_|evaluation_(?:win|score|timeout)_rate(?:_|$)|policy_entropy_|gradient_noise_|(?:actor|critic)_gradient_|policy_lag_|curriculum_|self_play_)/.test(name))
            return 'Learning outcomes';
        if(knownPerformanceMetrics.includes(key)||knownPerformanceMetrics.includes(name)||
            Boolean(hubBeesDiagnosticMetricDescription(key)))
            return 'Performance and resources';
        return other;
    }
    const knownPerformanceMetrics=[
        'total_ppo_updates','update_wall_time','elapsed_training_seconds',
        'training_steps_this_job','ppo_updates_this_job','environment_steps_per_second',
        'ppo_update_seconds','ppo_busy_fraction','ppo_minibatches_per_second',
        'active_training_time',
        'pipeline_collection_work_share','pipeline_optimization_work_share',
        'pipeline_collection_dominant','pipeline_optimization_dominant',
        'pipeline_remote_wait_work_share','pipeline_merge_work_share',
        'pipeline_remote_exposed_work_share','pipeline_remote_wait_owner',
        'pipeline_remote_wait_competing_collectors',
        'remote_collector_exposed_wait_seconds','remote_collectors_pending_after_local',
        'remote_collector_co_limiting_count',
        'remote_collector_exposed_wait_owner',
        'remote_transport_new_connections',
        'remote_transport_reused_collectors',
        'remote_transport_connect_max_seconds',
        'remote_transport_connect_owner',
        'remote_connect_exposed_seconds',
        'remote_network_launch_delay_seconds',
        'remote_network_prep_exposed_seconds',
        'collector_dispatch_queue_peak','collector_dispatch_queue_max_seconds',
        'collector_dispatch_tail_seconds','collector_dispatch_tail_owner',
        'pipeline_collector_dispatch_pressure','pipeline_collector_dispatch_owner',
        'local_lease_ram_charged_mb',
        'local_lease_ram_headroom_mb',
        'remote_snapshot_cache_hits',
        'remote_snapshot_staged_bytes',
        'remote_snapshot_unstaged_bytes',
        'remote_snapshot_unstaged_ratio',
        'pipeline_remote_connection_reuse_ratio',
        'pipeline_remote_connect_pressure',
        'pipeline_remote_connect_owner',
        'pipeline_remote_prep_pressure',
        'pipeline_remote_wait_dominant','pipeline_merge_dominant',
        'pipeline_cpu_lease_pressure','pipeline_cpu_throttle_pressure',
        'pipeline_ram_lease_pressure','pipeline_gpu_host_busy_pressure',
        'pipeline_gpu_mixed_host_evidence','pipeline_gpu_host_busy_device_share',
        'pipeline_gpu_host_mean_busy_fraction',
        'pipeline_cpu_underuse_evidence','pipeline_gpu_idle_evidence',
        'pipeline_timing_sample_count','rollout_engine_measured_work_share',
        'rollout_inference_measured_work_share',
        ...Array.from({length:17},(_,i)=>'collector_'+i+'_turnaround_overhead_share'),
        'engine_steps','engine_steps_per_second',
        'simulation_match_steps','simulation_match_steps_per_second',
        'ant_decisions',
        'ant_decisions_per_second','group_states','group_states_per_second',
        'collection_seconds','rollout_model_refresh_seconds',
        'rollout_engine_step_seconds','rollout_observation_prepare_seconds',
        'rollout_learner_inference_seconds','rollout_opponent_processing_seconds',
        'simulation_engine_roundtrip_seconds','simulation_dispatch_queue_seconds',
        'simulation_batch_wall_seconds','simulation_last_child_gap_seconds',
        'simulation_prefetch_overlap_seconds',
        'simulation_prefetch_engine_steps','optimization_seconds','overlap_seconds',
        'training_sim_queue_max_ratio','training_sim_queue_ratio_owner',
        'training_sim_queue_max_seconds','training_sim_queue_peak_shards',
        'training_sim_prestaged_actions',
        'training_sim_prestage_max_seconds',
        'training_sim_dispatch_copy_max_seconds',
        'training_sim_idle_tail_max_ratio',
        'training_sim_idle_tail_ratio_owner',
        'training_sim_owner_tail_max_seconds',
        'training_sim_idle_tail_work_share',
        'training_sim_tail_skew_pressure',
        'training_sim_queue_work_share','training_sim_queue_pressure',
        'training_sim_cpu_underuse_evidence',
        'training_sim_topology_trial_lineages','training_sim_topology_accepted',
        'training_cpu_lstm_boundary_batches','training_cpu_rollout_lstm_calls',
        'training_cpu_optimizer_threads_max','training_cpu_optimizer_threads_next',
        'training_cpu_optimizer_threads_settled','training_remote_cpu_optimizer_trials',
        'training_gpu_rollout_state_copy_batches','training_gpu_rollout_state_copy_bytes',
        'training_gpu_rollout_state_wait_seconds',
        'training_gpu_rollout_input_packs','training_gpu_rollout_input_seconds',
        'training_gpu_rollout_input_owner',
        'training_local_gpu_rollout_lineages','training_gpu_rollout_next_lineages',
        'training_gpu_rollout_trial',
        'training_sim_topology_rejected','training_sim_topology_unavailable',
        'training_sim_topology_unverified','training_sim_topology_migrations',
        'training_topology_max_migration_seconds',
        'training_topology_max_pred_gain_ratio','training_topology_migration_owner',
            'training_topology_sps_change_pct','training_topology_result_owner',
        'remote_policy_snapshot_seconds',
        'remote_opponent_snapshot_seconds','ppo_microbatches','states_per_microbatch','actor_grad_norm',
        'group_grad_norm','baseline_grad_norm','policy_lag',
        'rss_mb','job_memory_mb','job_peak_memory_mb','job_cpu_cores',
        'job_cpu_lease_utilization_pct','job_process_tasks',
        'job_cpu_throttled_seconds','job_cpu_throttle_events',
        'job_cpu_quota_periods','job_cpu_quota_throttled_periods_pct',
        'job_memory_lease_utilization_pct',
        'host_cpu_busy_pct','host_gpu_busy_pct','host_gpu_vram_mb',
        'host_gpu_temperature_c','host_gpu_hotspot_temperature_c',
        'host_gpu_power_w',
        'host_cpu_energy_wh',
        'host_gpu_energy_wh',
        'host_measured_energy_wh',
        'host_energy_coverage_pct',
        'run_measured_energy_wh',
        'run_measured_energy_kwh',
        'run_cpu_energy_wh',
        'run_gpu_energy_wh',
        'run_average_measured_power_w',
        'run_peak_measured_power_w',
        'run_steps_per_wh',
        'run_kwh_per_billion_steps',
        'run_energy_coverage_pct',
        'run_energy_unobserved_machine_seconds',
        'run_current_stage_energy_wh',
        'run_unassigned_stage_energy_wh',
        'lineage_measured_energy_wh',
        // The wire inventory supports up to 32 physical devices. Operators
        // can prioritize metrics for any pinned GPU before its first run.
        ...Array.from({length:32},(_,i)=>[
            'host_gpu_'+i+'_busy_pct',
            'host_gpu_'+i+'_used_vram_mb',
            'host_gpu_'+i+'_temperature_c',
            'host_gpu_'+i+'_hotspot_temperature_c',
            'host_gpu_'+i+'_power_w',
        ]).flat(),
        'remote_collector_join_wait_seconds','collection_merge_seconds',
        'data_preparation_seconds','inference_seconds','forward_seconds',
        'backward_seconds','optimizer_step_seconds','cpu_wait_seconds',
        'gpu_transfer_seconds','network_transfer_seconds',
        'broker_queue_seconds','serialization_seconds','checkpoint_seconds',
        'ppo_profile_host_seconds','ppo_advantages_seconds',
        'ppo_ordering_seconds','ppo_zero_grad_seconds',
        'ppo_grouping_seconds','ppo_data_preparation_seconds',
        'ppo_forward_loss_seconds','ppo_loss_finite_check_seconds',
        'ppo_backward_seconds','ppo_metric_readback_seconds',
        'ppo_diagnostic_aggregation_seconds',
        'ppo_gradient_processing_seconds','ppo_optimizer_step_seconds',
        'ppo_parameter_finite_check_seconds','ppo_gpu_stream_sync_seconds',
        'ppo_gpu_stream_interval_seconds',
        'simulation_active_matches','simulation_target_matches',
        'simulation_concurrency_adjustments','simulation_tuner_accepted',
        'simulation_tuner_settled','simulation_tuner_trial','simulation_target_restored',
        'simulation_memory_rejected_trials','simulation_workload_reprobes',
        'simulation_inconclusive_trials',
        'simulation_proven_target','simulation_engine_memory_mb',
        'simulation_learner_memory_mb','simulation_total_charged_memory_mb',
        'simulation_ram_lease_headroom_mb',
        'ppo_minibatches','ppo_gpu_pixel_budget',
        'ppo_diagnostic_readbacks','ppo_diagnostic_rows',
        'ppo_prestaged_board_bytes','ppo_prestaged_board_states',
        'ppo_reused_board_states',
        'rollout_inference_shape_groups','rollout_inference_readbacks',
        'rollout_inference_forward_chunks','rollout_opponent_shape_groups','rollout_opponent_readbacks',
        'rollout_board_uploads_saved','rollout_board_packed_bytes',
        'ppo_board_pixel_samples',
        'ppo_max_board_cells','ppo_unique_board_shapes',
        'evaluation_seconds','collector_count',
        'collector_auto_balance_adjustments',
        'collector_auto_balance_accepted','collector_auto_balance_settled',
        'collector_balance_changed_next_update',
        'collector_balance_predicted_gain_ratio','collector_balance_noisy_rollbacks',
        'collector_balance_drift_reprobes',
        'collector_balance_trial_sps_gain',
        'gpu_role_optimizer_lease_index','gpu_role_primary_lease_index','gpu_role_startup_seconds',
        'rollout_model_refresh_groups',
        'gpu_role_probe_valid','gpu_role_estimated_gain_ratio',
        // The TinyBrains learner, local GPU collectors and up to eight
        // network workers can occupy seventeen separately measured slots.
        ...Array.from({length:17},(_,i)=>[
            'collector_'+i+'_ant_decisions',
            'collector_'+i+'_engine_steps',
            'collector_'+i+'_simulation_match_steps',
            'collector_'+i+'_match_steps_per_second',
            'collector_'+i+'_inference_shape_groups',
            'collector_'+i+'_inference_readbacks',
            'collector_'+i+'_inference_forward_chunks',
            'collector_'+i+'_board_uploads_saved',
            'collector_'+i+'_board_packed_bytes',
            'collector_'+i+'_opponent_shape_groups',
            'collector_'+i+'_opponent_readbacks',
            'collector_'+i+'_sim_matches',
            'collector_'+i+'_sim_target',
            'collector_'+i+'_sim_changes',
            'collector_'+i+'_sim_accepted',
            'collector_'+i+'_sim_settled',
            'collector_'+i+'_sim_rss_mb', // Historical RSS-era reports.
            'collector_'+i+'_sim_engine_charged_mb',
            'collector_'+i+'_sim_learner_mb',
            'collector_'+i+'_sim_charged_mb',
            'collector_'+i+'_sim_ram_headroom_mb',
            'collector_'+i+'_sim_engine_roundtrip_seconds',
            'collector_'+i+'_sim_dispatch_queue_seconds',
            'collector_'+i+'_sim_batch_wall_seconds',
            'collector_'+i+'_sim_last_child_gap_seconds',
            'collector_'+i+'_sim_prefetch_engine_steps',
            'collector_'+i+'_sim_prefetch_overlap_seconds',
            'collector_'+i+'_sim_last_child_gap_share',
            'collector_'+i+'_sim_exposed_wait_share',
            'collector_'+i+'_sim_dispatch_queue_share',
            'collector_'+i+'_sim_inflight_factor',
            'collector_'+i+'_sim_straggler_pressure',
            'collector_'+i+'_sim_dispatch_pressure',
            'collector_'+i+'_action_target',
            'collector_'+i+'_elapsed_seconds',
            'collector_'+i+'_rollout_engine_step_seconds',
            'collector_'+i+'_observation_prepare_seconds',
            'collector_'+i+'_learner_inference_seconds',
            'collector_'+i+'_opponent_processing_seconds',
            'collector_'+i+'_max_stage_work_share',
            ...['engine','observation','inference','opponent'].map(
                stage=>'collector_'+i+'_stage_'+stage+'_dominant'),
            'collector_'+i+'_roundtrip_seconds',
            'collector_'+i+'_service_seconds',
            'collector_'+i+'_record_encode_seconds',
            'collector_'+i+'_record_encode_work_share',
            'collector_'+i+'_record_encode_pressure',
            'collector_'+i+'_serialize_seconds',
            'collector_'+i+'_compress_seconds',
            'collector_'+i+'_send_seconds',
            'collector_'+i+'_receive_seconds',
            'collector_'+i+'_decode_seconds',
            'collector_'+i+'_ingestion_seconds',
            'collector_'+i+'_worker_receive_seconds',
            'collector_'+i+'_worker_decode_seconds',
            'collector_'+i+'_request_wire_bytes',
            'collector_'+i+'_response_wire_bytes',
            'collector_'+i+'_model_prepare_seconds',
            'collector_'+i+'_snapshot_cache_files',
            'collector_'+i+'_snapshot_cache_bytes',
            'collector_'+i+'_decisions_per_second',
            'collector_'+i+'_engine_steps_per_second',
        ]).flat()];
    function frozenTrainConfiguration(job) {
        if(!job||state?.configurations?.some(c=>c.id===job.configuration_id&&c.active===false)||!['bees_native','tinybrains','courier'].includes(job.project_id)||
            !/^[a-f0-9]{64}$/.test(job.configuration_sha256||'')||
            !job.frozen_parameters||typeof job.frozen_parameters!=='object'||
            (job.project_id==='bees_native'&&(job.frozen_parameters.wan_actors||0)>0))return null;
        const parameters=structuredClone(job.frozen_parameters);
        delete parameters.rollout_endpoints;
        delete parameters.remote_lineage_plan;
        delete parameters.shared_policy_cpus;
        return {id:'frozen-job:'+job.id+':'+job.configuration_sha256,
            revision:job.configuration_revision,name:job.configuration_name,
            project_id:job.project_id,parameters,sourceJob:job,
            evaluation_monitor:job.evaluation_monitor,evaluation_stop:job.evaluation_stop};
    }
    function selectedTrainConfiguration(wanted=project) {
        const id=$('hub-job-configuration').value;
        if(!state)return null;
        if(id.startsWith('frozen-job:')) {
            const source=frozenTrainConfiguration(state.jobs.find(j=>j.id===id.split(':')[1]));
            return source?.id===id&&source.project_id===wanted?source:null;
        }
        return state.configurations.find(c=>c.active!==false&&c.project_id===wanted&&c.id===id)||null;
    }
    function renderJobMetricSelection(force=false) {
        const select=$('hub-job-metrics');
        if(!select||!state)return;
        const configuration=selectedTrainConfiguration();
        const params=configuration?.parameters||{};
        const settings=state.projects.find(item=>item.id===project);
        const savedDefaults=Array.isArray(settings?.default_metric_selection)
            ?settings.default_metric_selection:null;
        const defaultSelection=savedDefaults??defaultJobMetrics[project]??
            defaultJobMetrics.other;
        const requested=jobMetricChoicesByProject.get(project) ??
            new Set(defaultSelection);
        const available=new Set();
        const observed=new Set();
        let resourceGpuCount=0;
        try {
            const resources=JSON.parse($('hub-job-resources').value);
            resourceGpuCount=resources.gpu_count??resources.gpus?.length??0;
        }catch {} // An unfinished resource edit cannot create GPU capabilities.
        const gpuEnabled=Number.isSafeInteger(resourceGpuCount)&&resourceGpuCount>0;
        const machines=state.machines.filter(machine=>
            machine.status==='connected'&&machine.local_executor_enabled===true&&
            machine.installed_projects?.includes(project));
        const matching=machines.filter(machine=>{
            const entry=machine.design_catalog?.[project];
            if(!entry)return false;
            return project==='bees_native'
                ?entry.worker_sha256===params.worker_sha256&&
                    (!params.worker_payload_sha256||
                        entry.worker_payload_sha256===params.worker_payload_sha256)&&
                    (!params.wan_release_sha256||
                        entry.wan_release_sha256===params.wan_release_sha256)&&
                    entry.trainer_sha256===params.trainer_sha256&&
                    entry.runtime_version===params.runtime_version&&
                    ((params.wan_actors||0)===0||
                        entry.wan_key_fingerprint===params.wan_key_fingerprint)
                :project==='courier'
                ?entry.config_sha256===params.config_sha256&&
                    (!params.training_schema_sha256||
                        params.training_schema_sha256===entry.training_schema_sha256)
                :project==='tinybrains'
                    ?entry.profiles?.[params.profile]?.profile_sha256===params.profile_sha256
                    :false;
        });
        for(const machine of matching) {
            const entry=machine.design_catalog[project];
            const catalog=entry.metric_catalog||{};
            const add=group=>{for(const name of catalog[group]||[])available.add(name);};
            add('base');
            if(project==='courier') {
                const defaults=Object.fromEntries(entry.fields.map(field=>[
                    field.key,field.default,
                ]));
                const setting=key=>params.design_overrides?.[key]??defaults[key];
                if(setting('colony')===true)add('colony');
                if(setting('colony')===true&&setting('evolution')===true)add('evolution');
                if(setting('colony')===true&&setting('communication')===true)add('communication');
                if(setting('speed_enabled')===true)add('speed');
                if(setting('food_spawn_mode')==='patches')add('patches');
                if(params.reporting_benchmarks===true)add('reporting');
            }
            if(gpuEnabled)add('gpu');
        }
        // Archived observations are genuine evidence only for the exact saved
        // configuration revision, not another project's/mode's runs. Do not
        // turn previously requested but never reported keys into capabilities.
        if(configuration)for(const job of state.jobs) {
            if(configuration.sourceJob?job.id!==configuration.sourceJob.id:
                job.configuration_id!==configuration.id||
                job.configuration_revision!==configuration.revision)continue;
            for(const name of Object.keys(job.live_execution?.progress?.metrics||{}))
                observed.add(name);
            for(const name of Object.keys(job.final_progress?.metrics||{}))
                observed.add(name);
        }
        if(configuration&&comparisonProject===project)
            for(const item of comparisonData?.samples||[]) {
                const job=state.jobs.find(j=>j.id===item.job_id);
                if(configuration.sourceJob?job?.id!==configuration.sourceJob.id:
                    job?.configuration_id!==configuration.id||
                    job.configuration_revision!==configuration.revision)continue;
                for(const point of item.points||[])
                    for(const name of Object.keys(point.metrics||{}))observed.add(name);
            }
        // Host/job measurements are independent of which trainer metrics a
        // project publishes. GPU counters only exist for GPU-bound jobs.
        if(configuration&&machines.length) {
            for(const name of ['job_cpu_cores','job_cpu_lease_utilization_pct',
                'job_memory_mb','job_peak_memory_mb','job_process_tasks',
                'job_memory_lease_utilization_pct','host_cpu_busy_pct',
                'host_cpu_energy_wh',
                'host_gpu_energy_wh',
                'host_measured_energy_wh',
                'host_energy_coverage_pct',
                'run_measured_energy_wh',
                'run_measured_energy_kwh',
                'run_cpu_energy_wh',
                'run_gpu_energy_wh',
                'run_average_measured_power_w',
                'run_peak_measured_power_w',
                'run_steps_per_wh',
                'run_kwh_per_billion_steps',
                'run_energy_coverage_pct',
                'run_energy_unobserved_machine_seconds',
                'run_current_stage_energy_wh',
                'run_unassigned_stage_energy_wh',
                'lineage_measured_energy_wh',
                ])
                available.add(name);
            if(machines.some(machine=>machine.agent_platform==='linux'))
                for(const name of ['job_cpu_throttled_seconds',
                    'job_cpu_throttle_events','job_cpu_quota_periods',
                    'job_cpu_quota_throttled_periods_pct'])
                    available.add(name);
            if(gpuEnabled&&machines.some(machine=>(machine.verified_gpus||[]).length)) {
                for(const name of ['host_gpu_busy_pct','host_gpu_vram_mb',
                    'host_gpu_power_w','host_gpu_temperature_c',
                    'host_gpu_hotspot_temperature_c'])available.add(name);
                for(let i=0;i<Math.min(2,resourceGpuCount);i++)
                    for(const suffix of ['busy_pct','used_vram_mb','power_w',
                        'temperature_c','hotspot_temperature_c'])
                        available.add('host_gpu_'+i+'_'+suffix);
            }
        }
        // Earlier recordings may contain metrics added to an adapter after
        // an experiment was queued. They remain selectable for that exact
        // configuration, but not when CPU-only or mode-specific constraints
        // rule out the measurement.
        const declared=new Set(matching.flatMap(machine=>
            Object.values(machine.design_catalog?.[project]?.metric_catalog||{}).flat()));
        for(const name of observed) {
            if(!gpuEnabled&&name.startsWith('host_gpu'))continue;
            // A metric supported only in another mode is not an option for
            // this frozen configuration, even if that name was once recorded.
            if(declared.has(name)&&!available.has(name))continue;
            if(project==='courier'&&matching.length) {
                const fields=matching[0].design_catalog.courier.fields;
                const defaults=Object.fromEntries(fields.map(f=>[f.key,f.default]));
                const setting=key=>params.design_overrides?.[key]??defaults[key];
                if(name.startsWith('colony_')&&setting('colony')!==true)continue;
                if(name.startsWith('benchmark_')&&params.reporting_benchmarks!==true)continue;
            }
            available.add(name);
        }
        // A rebuilt worker can temporarily make an existing Design incompatible.
        // Keep its selected metrics visible and removable instead of silently
        // reducing the frozen job preference to the remaining host counters.
        const all=[...new Set([...available,...(project==='bees_native'?requested:[])])]
            .filter(key=>/^[a-z][a-z0-9_]{0,99}$/.test(key)).sort();
        const changed=refreshSelectOptions(select,all.map(key=>{
            const unavailable=!available.has(key);
            const option=new Option(key+(unavailable?' · currently unavailable':observed.has(key)
                ?' · recorded':' · supported'),key);
            option.dataset.description=hubMetricDescription(key);
            option.title=option.dataset.description+'\n'+(unavailable
                ?'Preserved selection; the current configuration has not advertised this metric.'
                :observed.has(key)?'Previously recorded by this saved configuration revision.'
                :'Supported for this configuration; an individual run may not emit it.');
            option.selected=requested.has(key);
            option.dataset.category=metricCategory(key,'Other supported metrics');
            return option;
        }),force===true);
        if(changed)renderMetricPicker('hub-job-metrics','hub-job-metric-picker');
        $('hub-job-save-metric-defaults').disabled=metricDefaultsSaving||!configuration;
        $('hub-job-reset-metric-defaults').disabled=metricDefaultsSaving||
            savedDefaults===null;
        const inScope=defaultSelection.filter(key=>available.has(key)).length;
        const unavailable=defaultSelection.length-inScope;
        $('hub-job-metric-default-status').textContent=
            (savedDefaults===null
                ?'Built-in '+project+' defaults: '
                :'Saved '+project+' defaults: ')+
            defaultSelection.length+' metrics ('+inScope+' currently available'+
            (unavailable?', '+unavailable+' unavailable for this configuration':'')+
            ').'+(jobMetricChoicesByProject.has(project)
                ?' This job has unsaved selection changes.':'')+
            ' Only newly queued jobs inherit updated project defaults.';
    }
    function selectedJobMetrics() {
        return [...$('hub-job-metrics').selectedOptions].map(o=>o.value);
    }
    $('hub-job-metrics').addEventListener('change',()=>{
        jobMetricChoicesByProject.set(project,new Set(selectedJobMetrics()));
        saveView();
        const stateLabel=$('hub-job-metric-default-status');
        if(stateLabel)stateLabel.textContent='This job has a temporary metric selection. '+
            'Save it as project defaults to reuse it for future jobs.';
    });
    async function saveMetricDefaults(selection) {
        const current=state?.projects.find(item=>item.id===project);
        if(!current||metricDefaultsSaving)return;
        const projectId=current.id;
        const reset=selection===null;
        if(!confirm(reset
            ?'Restore built-in metric defaults for '+current.name+
                '? Saved job preferences and already queued jobs will not change.'
            :'Save '+selection.length+' selected metrics as project-wide defaults for '+
                current.name+'? New jobs across all configurations of this project will '+
                'inherit applicable selections. Already queued jobs remain unchanged.'))
            return;
        metricDefaultsSaving=true;
        let outcome=null;
        try {
            await action('hub/projects/metric-defaults',{
                project_id:projectId,
                expected_revision:current.metric_defaults_revision||0,
                metric_selection:selection,
            });
            jobMetricChoicesByProject.delete(projectId);
            saveView();
            outcome=reset
                ?'Restored built-in project metric defaults. Existing jobs unchanged.'
                :'Saved '+selection.length+
                    ' project metric defaults. Future jobs will inherit them.';
            await reload();
        }catch(error){
            outcome=error.message;
        }finally{
            metricDefaultsSaving=false;
            renderJobMetricSelection();
            if(project===projectId&&outcome)
                feedback('hub-job-metric-default-status',outcome);
        }
    }
    $('hub-job-save-metric-defaults').addEventListener('click',()=>{
        saveMetricDefaults(selectedJobMetrics());
    });
    $('hub-job-reset-metric-defaults').addEventListener('click',()=>{
        saveMetricDefaults(null);
    });
    function editSavedConfiguration(c) {
        if(designSaving)return false;
        editing={id:c.id,revision:c.revision};
        draftId=null;restoreDesign=null;
        $('hub-config-name').value=c.name;
        $('hub-config-json').value=JSON.stringify(c.parameters,null,2);
        tinyBrainsThreads.value=c.parameters.threads??'';
        tinyBrainsDevice.value=['cpu','dual'].includes(c.parameters.device)
            ?c.parameters.device:'';
        setEvaluationEditor(c.evaluation_monitor||c.evaluation_stop,
            Boolean(c.evaluation_monitor),c.evaluation_monitor?c.evaluation_stop:null);
        syncTinyBrainsEditor(c.parameters);
        renderDesignEditor(true);
        $('hub-config-save').textContent='Save revision';
        feedback('hub-config-message','Editing revision '+c.revision);
        saveView();
        return true;
    }
    // Shared inventory: verified immutable checkpoints whose source policy
    // ABI is approved by the machine that owns their model bytes.
    async function beesFrozenCheckpointChoices(parameters) {
        const choices=[],seen=new Set();
        const add=(job,sha,step)=>{
            if(!/^[a-f0-9]{64}$/.test(sha||'')||!job.assigned_machine_id||seen.has(job.id+sha))return;
            seen.add(job.id+sha);
            const pin={job_id:job.id,machine_id:job.assigned_machine_id,model_sha256:sha};
            const coordinate=step===0?'checkpoint 0 (untrained)':'checkpoint '+(step??'?');
            choices.push(new Option(hubJobLabel(job)+' · '+coordinate+' · '+sha.slice(0,8)+' · '+job.assigned_machine_id,JSON.stringify(pin)));
        };
        const eligible=state.jobs.filter(j=>{
            if(j.project_id!=='bees_native'||!parameters?.worker_payload_sha256)return false;
            const source=j.frozen_parameters||{};
            const owner=state.machines.find(machine=>machine.id===j.assigned_machine_id);
            const entry=owner?.design_catalog?.bees_native;
            const current=owner?.status==='connected'&&entry?.runtime_version===parameters.runtime_version&&
                entry.worker_payload_sha256===parameters.worker_payload_sha256;
            return current&&Array.isArray(entry.compatible_opponent_runtimes)
                ?entry.compatible_opponent_runtimes.includes(source.runtime_version)
                :source.worker_payload_sha256===parameters.worker_payload_sha256;
        });
        if(!eligible.length)return choices;
        const query=new URLSearchParams({project_id:'bees_native',scope:'checkpoints'});
        for(const job of eligible)query.append('job_id',job.id);
        const response=await fetch('/api/hub/progress?'+query,{cache:'no-store',
            signal:AbortSignal.timeout(60000)});
        const data=await response.json();
        if(!response.ok)throw Error(data.error||'Checkpoint history unavailable');
        const receipts=new Map((data.evaluations||[]).map(row=>[row.job_id,row.points]));
        const savedResponse=await fetch('/api/hub/bees/saved-opponents',{cache:'no-store',
            signal:AbortSignal.timeout(60000)});
        const savedData=await savedResponse.json();
        if(!savedResponse.ok)throw Error(savedData.error||'Saved opponent inventory unavailable');
        const savedByJob=new Map();
        for(const row of savedData.checkpoints||[]) {
            if(!savedByJob.has(row.job_id))savedByJob.set(row.job_id,[]);
            savedByJob.get(row.job_id).push(row);
        }
        for(const job of eligible) {
            const baseline=job.bees_baseline_checkpoint;
            if(baseline)add(job,baseline.checkpoint_sha256,baseline.steps_completed);
            if(job.checkpoint_ready_verified||job.checkpoint_stop_verified)
                add(job,job.checkpoint_model_sha256,job.final_progress?.steps_completed);
            for(const receipt of receipts.get(job.id)||[])
                if(receipt.dispatch_id===job.dispatch_id)add(job,receipt.checkpoint_sha256,receipt.steps_completed);
            for(const row of savedByJob.get(job.id)||[])add(job,row.model_sha256,row.step);
        }
        return choices;
    }

    function renderBeesHistoricalPoolEditor(configs) {
        let panel=$('hub-bees-historical-pool');
        if(!panel) {
            panel=document.createElement('div');
            panel.id='hub-bees-historical-pool';
            panel.className='hub-standalone';
            const table=$('hub-config-rows').closest('table');
            table.insertAdjacentElement('afterend',panel);
        }
        panel.hidden=project!=='bees_native';
        if(panel.hidden)return;
        if(!panel.children.length) {
            const title=document.createElement('h3');
            title.textContent='Frozen historical training opponents';
            const note=document.createElement('p');
            note.textContent='Select verified frozen checkpoints for a saved Design. They remain in the historical pool alongside rolling snapshots; each pool member has equal selection weight. The latest-opponent probability still controls current/current battles. All selected models must be on the same compatible learner machine. Select none to use rolling snapshots only.';
            const target=document.createElement('select');
            target.id='hub-bees-history-target';
            const roster=document.createElement('select');
            roster.id='hub-bees-history-opponents';roster.multiple=true;roster.size=8;
            const message=document.createElement('p');
            message.className='muted';message.id='hub-bees-history-message';
            const field=(label,input)=>{
                const row=document.createElement('label');
                row.className='hub-controls';
                row.append(document.createTextNode(label+' '),input);
                return row;
            };
            const key=pin=>pin.job_id+':'+pin.machine_id+':'+pin.model_sha256;
            let serial=0;
            let loadedRevision=null;
            const save=button('Save historical opponent pool',async()=>{
                try {
                    const config=state.configurations.find(c=>c.active!==false&&c.project_id==='bees_native'&&c.id===target.value);
                    if(!config||loadedRevision!==config.id+':'+config.revision)
                        throw Error('Refresh the historical opponent selection for the current Design revision.');
                    const opponents=[...roster.selectedOptions].map(o=>JSON.parse(o.value));
                    if(opponents.length>64||new Set(opponents.map(o=>o.model_sha256)).size!==opponents.length)
                        throw Error('Select up to 64 distinct checkpoint models.');
                    if(new Set(opponents.map(o=>o.machine_id)).size>1)
                        throw Error('Select checkpoints on one learner machine.');
                    const parameters={...config.parameters};
                    if(opponents.length)parameters.historical_opponents=opponents;
                    else delete parameters.historical_opponents;
                    delete parameters.curriculum_training_opponents;
                    const saved=await action('hub/configurations',{id:config.id,revision:config.revision,
                        project_id:'bees_native',name:config.name,parameters,
                        evaluation_stop:config.evaluation_stop??null,
                        evaluation_monitor:config.evaluation_monitor??null});
                    message.textContent='Saved revision '+saved.revision+' with '+opponents.length+' frozen historical opponents.';
                    await reload();
                }catch(error){message.textContent=String(error.message||error);}
            });
            const refresh=async()=>{
                const id=++serial;
                const config=state.configurations.find(c=>c.active!==false&&c.project_id==='bees_native'&&c.id===target.value);
                loadedRevision=null;save.disabled=true;
                if(!config){roster.replaceChildren();message.textContent='Save a Bees Design first.';return;}
                try {
                    const choices=await beesFrozenCheckpointChoices(config.parameters);
                    if(id!==serial)return;
                    const selected=config.parameters.historical_opponents||[];
                    const wanted=new Set(selected.map(key));
                    const known=new Set(choices.map(o=>key(JSON.parse(o.value))));
                    for(const pin of selected)if(!known.has(key(pin)))
                        choices.push(new Option('Previously selected · '+pin.model_sha256.slice(0,8)+' · '+pin.machine_id+' (not in current inventory)',JSON.stringify(pin)));
                    roster.replaceChildren(...choices);
                    for(const option of roster.options)option.selected=wanted.has(key(JSON.parse(option.value)));
                    loadedRevision=config.id+':'+config.revision;
                    save.disabled=false;
                    message.textContent=config.parameters.curriculum_training_opponents>0
                        ?'Automatic opponent pool is enabled (limit '+config.parameters.curriculum_training_opponents+'). Saving here switches back to manual selection.'
                        :choices.length?'Select checkpoints, then save a new Design revision.':
                        'No compatible verified checkpoints are available yet.';
                }catch(error){if(id===serial)message.textContent=String(error.message||error);}
            };
            panel.beesRefresh=refresh;
            target.addEventListener('change',()=>{panel.beesRevision=null;void refresh();});
            panel.append(title,note,field('Saved Design',target),field('Historical checkpoints (multi-select)',roster),
                button('Refresh checkpoints',refresh),save,message);
        }
        const target=$('hub-bees-history-target');
        const prior=target.value;
        refreshSelectOptions(target,configs.map(c=>new Option(c.name+' · revision '+c.revision,c.id)));
        if(configs.some(c=>c.id===prior))target.value=prior;
        const config=configs.find(c=>c.id===target.value);
        const revision=config?JSON.stringify([config.id,config.revision,state.machines.map(machine=>
            [machine.id,machine.status,machine.design_catalog?.bees_native?.runtime_version,
                machine.design_catalog?.bees_native?.compatible_opponent_runtimes])]):null;
        if(panel.beesRevision!==revision) {
            panel.beesRevision=revision;
            void panel.beesRefresh();
        }
    }

    function renderBeesSuiteEditor(configs,mount,available) {
        let editor=$('hub-bees-suite-editor');
        if(!editor) {
            editor=document.createElement('div');
            editor.id='hub-bees-suite-editor';
            editor.className='hub-standalone';
            mount.append(editor);
        }
        editor.hidden=project!=='bees_native';
        if(editor.hidden)return;
        if(!editor.children.length) {
            const title=document.createElement('h3');
            title.textContent='Create or reuse a checkpoint evaluation';
            const note=document.createElement('p');
            note.textContent='Choose the Design to attach this evaluation to and the saved environment to benchmark. Freeze one or more checkpoint models by their exact SHA-256. Each opponent is evaluated against both candidate factions, with equal match counts per faction. Frozen opponents currently need to be on the same learner machine.';
            const field=(label,input)=>{
                const row=document.createElement('label');
                row.className='hub-controls';
                row.append(document.createTextNode(label+' '),input);editor.append(row);
            };
            const select=id=>{
                const item=document.createElement('select');item.id=id;return item;
            };
            const numeric=(id,value,min,max)=>{
                const item=document.createElement('input');
                item.id=id;item.type='number';item.value=String(value);
                item.min=String(min);item.max=String(max);item.step='1';return item;
            };
            editor.append(title,note);
            const target=select('hub-bees-suite-target');
            const environment=select('hub-bees-suite-environment');
            const roster=select('hub-bees-suite-opponents');
            roster.multiple=true;roster.size=8;
            const matches=numeric('hub-bees-suite-matches',8,1,100);
            const seed=numeric('hub-bees-suite-seed',42,0,2147483647);
            const frequency=numeric('hub-bees-suite-frequency',5,1,1000000);
            const reuse=select('hub-bees-suite-reuse');
            const mode=select('hub-bees-suite-mode');
            mode.append(new Option('Manual frozen opponents','manual'),new Option('Automatic opponent snapshots','automatic'));
            const limit=numeric('hub-bees-suite-limit',20,1,64);
            const inventoryMessage=document.createElement('p');
            inventoryMessage.className='muted';
            field('Attach to saved Design',target);
            field('Evaluation opponent mode',mode);
            field('Automatic opponent limit',limit);
            const updateMode=()=>{
                const automatic=mode.value==='automatic';
                limit.disabled=!automatic;
                environment.disabled=automatic;
                roster.disabled=automatic;
                reuse.disabled=automatic;
                inventoryMessage.hidden=automatic;
                note.textContent=automatic
                    ?'Evaluate against the preceding curriculum stages’ frozen checkpoints and explicitly saved evaluation opponents, using the current stage environment. The pool grows up to the selected limit. No manual opponents are required.'
                    :'Choose the Design to attach this evaluation to and the saved environment to benchmark. Freeze one or more checkpoint models by their exact SHA-256. Each opponent is evaluated against both candidate factions, with equal match counts per faction. Frozen opponents currently need to be on the same learner machine.';
            };
            mode.addEventListener('change',updateMode);
            updateMode();
            field('Use environment from saved Design',environment);
            field('Reuse a saved evaluation (optional)',reuse);
            field('Frozen or scripted opponents (select one or more)',roster);
            field('Matches per opponent per faction',matches);
            field('Evaluation seed',seed);
            field('Evaluate every N checkpoints',frequency);
            const message=document.createElement('p');
            message.className='muted';message.id='hub-bees-suite-message';
            let refreshSerial=0;
            const refresh=async()=>{
                const serial=++refreshSerial;
                try {
                    const parameters=state.configurations.find(c=>c.active!==false&&c.id===target.value)?.parameters;
                    const frozen=await beesFrozenCheckpointChoices(parameters);
                    if(serial!==refreshSerial)return;
                    const selected=new Set([...roster.selectedOptions].map(o=>o.value));
                    const choices=[...['pursuit','strafe','stationary'].map(name=>new Option('Scripted '+name,'scripted:'+name)),...frozen];
                    roster.replaceChildren(...choices);
                    for(const option of roster.options)option.selected=selected.has(option.value);
                    inventoryMessage.textContent=frozen.length
                        ?'Available checkpoint models are listed by run, original step and digest. Checkpoint 0 is an initialized, untrained policy.'
                        :'No compatible verified checkpoint models are available. Enable a baseline evaluation on a fresh Bees run to publish its untrained checkpoint 0.';
                }catch(error){if(serial===refreshSerial)inventoryMessage.textContent=String(error.message||error);}
            };
            editor.beesRefresh=refresh;
            const loadMode=()=>{
                const config=state.configurations.find(c=>c.active!==false&&c.id===target.value);
                const automatic=config?.parameters?.curriculum_evaluation_opponents||0;
                // Record the loaded revision here, including user-driven target changes.
                // A subsequent state poll must not reset the unsaved mode/limit.
                editor.beesModeKey=config?config.id+':'+config.revision:'';
                mode.value=automatic?'automatic':'manual';
                limit.value=String(automatic||20);
                updateMode();
            };
            editor.beesLoadMode=loadMode;
            target.addEventListener('change',()=>{message.textContent='';loadMode();void refresh();});
            editor.append(button('Refresh available checkpoints',refresh),inventoryMessage);
            editor.append(button('Save evaluation on selected Design',async()=>{
                try {
                    const latest=state.configurations.filter(c=>c.active!==false&&c.project_id==='bees_native');
                    const config=latest.find(c=>c.id===target.value);
                    const source=latest.find(c=>c.id===environment.value);
                    const previous=latest.find(c=>c.id===reuse.value&&c.parameters?.evaluation_profile==='design-v1');
                    const automatic=mode.value==='automatic';
                    if(!config||(!automatic&&!source&&!previous))throw Error('Select a target and source Design.');
                    const maxOpponents=Number(limit.value);
                    if(automatic&&(!(config.parameters.opponent_snapshot_interval>0||
                        (config.parameters.opponent_snapshot_on_stage_change??1)===1&&config.parameters.curriculum)||!Number.isSafeInteger(maxOpponents)||
                        maxOpponents<1||maxOpponents>64||
                        !state.machines.some(m=>m.design_catalog?.bees_native?.curriculum_opponent_pools===true&&
                            m.design_catalog.bees_native.runtime_version===config.parameters.runtime_version)))
                        throw Error('Automatic evaluation requires an enabled opponent snapshot schedule, a current worker release, and a limit from 1 to 64.');
                    if(!advertisedEvaluationSuites().has('bees_design_v1'))throw Error('Activate a current Bees worker release first.');
                    const definition=automatic?{environment_args:[],opponents:[],faction_balanced:true}:{...(previous?previous.parameters.evaluation_definition:{
                        environment_args:[...(source.parameters.environment_args||[])].filter(a=>!a.startsWith('--rl-scenario-seed')),
                        opponents:[...roster.selectedOptions].map(o=>o.value.startsWith('scripted:')?o.value.slice(9):JSON.parse(o.value)),
                    }),faction_balanced:true};
                    const n=!automatic&&previous?previous.parameters.evaluation_matches:Number(matches.value);
                    const evaluationSeed=!automatic&&previous?previous.parameters.evaluation_seed:Number(seed.value);
                    const every=Number(frequency.value);
                    if(!automatic&&(!definition?.opponents?.length||definition.opponents.length>8))
                        throw Error('Manual evaluation requires 1–8 opponents.');
                    if(!Number.isSafeInteger(n)||n<1||n>100||
                        !Number.isSafeInteger(evaluationSeed)||evaluationSeed<0||evaluationSeed>2147483647||
                        !Number.isSafeInteger(every)||every<1||every>1000000)
                        throw Error('Enter valid match, seed and cadence values.');
                    const parameters={...config.parameters,evaluation_profile:'design-v1',
                        evaluation_definition:definition,evaluation_matches:n,evaluation_seed:evaluationSeed};
                    if(automatic)parameters.curriculum_evaluation_opponents=maxOpponents;
                    else delete parameters.curriculum_evaluation_opponents;
                    const saved=await action('hub/configurations',{id:config.id,revision:config.revision,
                        project_id:'bees_native',name:config.name,parameters,evaluation_stop:null,
                        evaluation_monitor:{suite_id:'bees_design_v1',min_trials:2*n*(automatic?1:definition.opponents.length),
                            every_n_checkpoints:every,include_baseline:true,include_final:true,
                            preferred_metrics:['bee_win_rate','human_win_rate','bee_win_count','human_win_count','bee_loss_count','human_loss_count','bee_draw_count','human_draw_count','bee_timeout_count','human_timeout_count']}});
                    message.textContent='Saved revision '+saved.revision+(automatic?' with automatic evaluation opponents.':' with balanced Bee/Human checkpoint evaluations, including baseline and final.');
                    await reload();
                }catch(error){message.textContent=String(error.message||error);}
            }),message);
            roster.replaceChildren(...['pursuit','strafe','stationary'].map(name=>new Option('Scripted '+name,'scripted:'+name)));
        }
        const options=configs.map(c=>new Option(c.name+' · revision '+c.revision,c.id));
        for(const id of ['hub-bees-suite-target','hub-bees-suite-environment']) {
            const element=$(id),prior=element.value;
            refreshSelectOptions(element,options.map(o=>new Option(o.text,o.value)));
            if(configs.some(c=>c.id===prior))element.value=prior;
        }
        const reuse=$('hub-bees-suite-reuse'),prior=reuse.value;
        refreshSelectOptions(reuse,[new Option('Create new definition',''),...configs.filter(c=>
            c.parameters?.evaluation_profile==='design-v1'&&!c.parameters.curriculum_evaluation_opponents).map(c=>new Option(c.name+' · revision '+c.revision,c.id))]);
        if([...reuse.options].some(o=>o.value===prior))reuse.value=prior;
        const selectedConfig=configs.find(c=>c.id===$('hub-bees-suite-target').value);
        const modeKey=selectedConfig?selectedConfig.id+':'+selectedConfig.revision:'';
        if(editor.beesModeKey!==modeKey)editor.beesLoadMode();
        const parameters=selectedConfig?.parameters;
        const capabilities=state.machines.map(machine=>[machine.id,machine.status,
            machine.design_catalog?.bees_native?.runtime_version,
            machine.design_catalog?.bees_native?.compatible_opponent_runtimes]);
        const inventory=JSON.stringify([parameters?.worker_payload_sha256,parameters?.runtime_version,capabilities,...state.jobs.filter(j=>j.project_id==='bees_native').map(j=>
            [j.id,j.bees_baseline_checkpoint?.checkpoint_sha256,j.checkpoint_model_sha256,
                j.checkpoint_ready_verified,j.checkpoint_stop_verified,j.evaluation_archive_ack])]);
        if(editor.beesInventory!==inventory) {
            editor.beesInventory=inventory;
            void editor.beesRefresh();
        }
        if(!available.has('bees_design_v1'))$('hub-bees-suite-message').textContent=
            'Rebuild and activate the new Bees worker release to enable saved Design evaluations.';
    }

    async function beesEvaluationAction(payload,confirmation) {
        if(beesEvaluationBusy||confirmation&&!confirm(confirmation))return;
        beesEvaluationBusy=true;beesEvaluationMessage='';
        renderBeesEvaluationManagement();
        try {
            const response=await fetch('/api/hub/local-services/evaluators',{
                method:'POST',headers:{'Content-Type':'application/json'},
                body:JSON.stringify({project:'bees_native',confirm_action:true,...payload}),
            });
            const data=await response.json();
            if(!response.ok)throw Error(data.error||'Evaluation management request failed.');
            beesEvaluationMessage=payload.action==='cancel-current'
                ?'Cancellation requested. Capacity stays reserved until verified container cleanup.'
                :'Evaluation scheduling setting saved.';
            await reload();
        }catch(error){beesEvaluationMessage=String(error.message||error);}
        finally{beesEvaluationBusy=false;renderBeesEvaluationManagement();}
    }
    function renderBeesEvaluationManagement() {
        const mount=$('hub-bees-evaluation-management');
        if(!mount||project!=='bees_native'||!state)return;
        mount.replaceChildren();
        const controls=state.bees_evaluation_control||{};
        const heading=document.createElement('h4');
        heading.textContent='Manage independent Bees evaluations';
        mount.append(heading);
        const actions=document.createElement('div');
        actions.className='hub-controls';
        const controlButton=(label,payload,confirmation)=>{
            const element=button(label,()=>beesEvaluationAction(payload,confirmation));
            element.disabled=beesEvaluationBusy;
            return element;
        };
        const policy=controls.priority==='training'?'training':'evaluation';
        const priority=document.createElement('select');
        priority.setAttribute('aria-label','Bees evaluation scheduling priority');
        priority.append(new Option('Evaluation: use remaining capacity','evaluation'),
            new Option('Training: yield to placeable queued jobs','training'));
        priority.value=policy;priority.disabled=beesEvaluationBusy;
        priority.addEventListener('change',()=>beesEvaluationAction({
            action:'set-priority',priority:priority.value,
        }));
        actions.append(controlButton(controls.paused?'Resume automatic evaluations':'Pause automatic evaluations',
            {action:controls.paused?'resume-scheduling':'pause-scheduling'}),
            document.createTextNode(' Scheduling priority '),priority);
        mount.append(actions);
        const note=document.createElement('p');
        note.className='muted';
        note.textContent=(controls.paused?'Automatic scheduling paused. ':'Automatic scheduling enabled. ')+
            'Pausing or changing priority prevents new evaluation leases, not an existing evaluation. '+
            'Cancel current & pause run stops only the independent evaluation and retains its reservation until cleanup. '+
            'An interrupted checkpoint is retired when the run resumes evaluation. Training is not stopped; pausing may delay final evaluation or promotion.';
        mount.append(note);
        const message=document.createElement('p');
        message.setAttribute('role','status');message.className='hub-notice';
        message.textContent=beesEvaluationMessage;mount.append(message);
        const leases=(state.reservations||[]).filter(l=>l.evaluator_owner==='bees-local'&&
            ['offered','acknowledged'].includes(l.status));
        const jobs=state.jobs.filter(j=>j.project_id==='bees_native'&&
            (leases.some(l=>l.evaluator_job_id===j.id)||beesEvaluationWork.has(j.id)||
             j.bees_evaluation_paused||j.bees_evaluation_work_pending||
             j.bees_evaluation_history_pending||j.bees_evaluation_failure_pending||j.last_evaluation));
        const rank=job=>{
            if(leases.some(l=>l.evaluator_job_id===job.id))return 0;
            const work=beesEvaluationWork.get(job.id);
            const inv=beesEvaluationStatusFresh?work?.inventory:null;
            if(job.bees_evaluation_work_pending||job.bees_evaluation_history_pending||
                job.bees_evaluation_failure_pending||inv?.pending||inv?.queued_count||
                work?.checkpoint_work_pending||work?.history_pending||work?.failure_pending)
                return 1;
            return ['running','start_requested','launch_requested','stop_requested','unverified'].includes(job.status)?2:3;
        };
        jobs.sort((a,b)=>rank(a)-rank(b)||
            String(b.created_at||'').localeCompare(String(a.created_at||''))||
            a.id.localeCompare(b.id));
        const pages=Math.max(1,Math.ceil(jobs.length/BEES_EVALUATIONS_PER_PAGE));
        beesEvaluationPage=Math.min(beesEvaluationPage,pages-1);
        const offset=beesEvaluationPage*BEES_EVALUATIONS_PER_PAGE;
        if(jobs.length) {
            const pager=document.createElement('div');
            pager.className='hub-controls';
            const previous=button('Previous',()=>{
                beesEvaluationPage--;renderBeesEvaluationManagement();
            });
            previous.disabled=beesEvaluationPage===0;
            const next=button('Next',()=>{
                beesEvaluationPage++;renderBeesEvaluationManagement();
            });
            next.disabled=beesEvaluationPage===pages-1;
            pager.append(previous,document.createTextNode(
                ' Runs '+(offset+1)+'–'+Math.min(offset+BEES_EVALUATIONS_PER_PAGE,jobs.length)+
                ' of '+jobs.length+' · active work first, newest runs first '),next);
            mount.append(pager);
        }
        if(!beesEvaluationStatusFresh||!beesEvaluationInventoryAvailable) {
            const warning=document.createElement('p');
            warning.className='muted';
            warning.textContent=!beesEvaluationStatusFresh
                ?(beesEvaluationStatusReceived?'Live evaluation status unavailable; showing last received verified history.':'Waiting for live evaluation status.')
                :'Local evaluator identity temporarily unverified; verified history remains available.';
            mount.append(warning);
        }
        const evaluationDetails=(key,label,content)=>{
            const details=document.createElement('details');
            details.open=beesEvaluationExpanded.has(key);
            const summary=document.createElement('summary');
            summary.textContent=label;
            details.append(summary,content);
            details.addEventListener('toggle',()=>{
                if(details.open)beesEvaluationExpanded.add(key);
                else beesEvaluationExpanded.delete(key);
            });
            return details;
        };
        const duration=timestamp=>{
            const seconds=Math.max(0,Math.floor((Date.now()-Date.parse(timestamp))/1000));
            return Number.isFinite(seconds)?Math.floor(seconds/60)+'m '+seconds%60+'s':'unknown';
        };
        if(!jobs.length) {
            const line=document.createElement('p');
            line.textContent=beesEvaluationStatusFresh?'No reported Bees evaluation runs.':
                'Evaluation run inventory unavailable.';
            mount.append(line);
        }
        for(const job of jobs.slice(offset,offset+BEES_EVALUATIONS_PER_PAGE)) {
            const lease=leases.find(l=>l.evaluator_job_id===job.id);
            const work=beesEvaluationWork.get(job.id);
            const inv=beesEvaluationStatusFresh?work?.inventory:null;
            const activeInventory=lease&&inv?.lease_id===lease.id?inv:null;
            const row=document.createElement('div');
            row.className='hub-standalone';
            const title=document.createElement('strong');
            title.textContent=hubJobLabel(job)+' · '+(job.assigned_machine_id||'unknown machine');
            row.append(title);
            const status=document.createElement('p');
            const paused=job.bees_evaluation_paused===true;
            const pending=inv?.pending;
            const queued=inv?.queued_count;
            const hasWork=Boolean(pending||queued||job.bees_evaluation_work_pending||
                job.bees_evaluation_history_pending||job.bees_evaluation_failure_pending||
                work?.checkpoint_work_pending||work?.history_pending||work?.failure_pending);
            if(lease) {
                const progress=activeInventory?.progress;
                status.textContent=(lease.evaluator_cancel_requested_at?'Cancellation requested':
                    activeInventory?.container_state==='running'?'Running':'Evaluator reserved')+
                    ' · '+(activeInventory?.pending?'checkpoint '+activeInventory.pending.step.toLocaleString()+' · ':'')+
                    (progress?progress.completed+(progress.total?'/'+progress.total:'')+' '+progress.unit+' complete · ':'')+
                    lease.resources.cpus+' CPUs · '+lease.resources.ram_mb.toLocaleString()+' MiB · '+
                    lease.evaluator_workers+' workers · elapsed '+duration(
                        activeInventory?.container_state==='running'?activeInventory.started_at:lease.created_at);
            }else {
                const unknown=!beesEvaluationStatusFresh||!beesEvaluationInventoryAvailable||
                    (inv?.issue&&!Number.isSafeInteger(queued));
                status.textContent=(paused?'Run scheduling paused':
                    unknown?'Live evaluator status unavailable':
                    controls.paused&&hasWork?'Independent scheduling paused':
                    hasWork?'Evaluation work pending':'No active evaluation')+
                    (pending?' · pending checkpoint '+pending.step.toLocaleString():'');
            }
            row.append(status);
            if(!lease&&beesEvaluationStatusFresh&&hasWork) {
                const prefix='Job '+job.id.slice(0,8)+': ';
                const blocked=beesEvaluationScheduleIssues.find(issue=>
                    typeof issue==='string'&&issue.startsWith(prefix));
                if(blocked) {
                    const diagnostic=document.createElement('p');
                    diagnostic.setAttribute('role','status');
                    diagnostic.textContent='Evaluator not started: '+blocked.slice(prefix.length);
                    row.append(diagnostic);
                }
            }
            if(inv&&Number.isSafeInteger(queued)) {
                const line=document.createElement('p');
                line.textContent=queued+' queued · '+inv.local_completed_count+
                    ' locally completed · '+inv.local_failed_count+' failed attempts';
                row.append(line);
                if(queued) {
                    const list=document.createElement('p');
                    list.textContent=inv.queued.map(item=>item.step.toLocaleString()+' ('+
                        item.sha256.slice(0,8)+')').join(', ');
                    row.append(evaluationDetails(job.id+':queue',
                        'Queued checkpoint steps (first '+inv.queued.length+')',list));
                }
            }
            const receipt=job.last_evaluation||work?.latest_receipt;
            if(receipt) {
                const result=document.createElement('p');
                result.textContent='Latest accepted evaluation'+
                    (Number.isSafeInteger(receipt.steps_completed)?' · checkpoint '+receipt.steps_completed.toLocaleString():'')+
                    (Number.isSafeInteger(receipt.trials)?' · '+receipt.trials+' trials':'')+
                    (Number.isSafeInteger(receipt.successes)?' · '+receipt.successes+' successes':'')+
                    '. Full recorded results in Monitor and Compare.';
                row.append(result);
            }
            if(work?.history) {
                const history=work.history;
                const list=document.createElement('ul');
                for(const item of history.recent) {
                    const line=document.createElement('li');
                    line.textContent=(Number.isSafeInteger(item.step)?'Checkpoint '+item.step.toLocaleString()+' · ':'')+
                        (item.sha256?item.sha256.slice(0,8)+' · ':'')+
                        item.status+(item.status==='completed'&&Number.isSafeInteger(item.trials)
                            ?' · '+item.trials+' trials, '+item.successes+' successes':'')+
                        (item.reason?' · '+item.reason:'')+
                        (item.observed_at?' · '+item.observed_at.replace('T',' ').slice(0,19)+' UTC':'');
                    list.append(line);
                }
                row.append(evaluationDetails(job.id+':history',
                    'Verified history: '+history.completed_count+' completed · '+history.failed_count+
                    ' failed attempts (latest '+history.recent.length+' shown)',list));
            }
            if(work?.last_cancelled_at) {
                const line=document.createElement('p');
                line.textContent='Last requested cancellation: container cleanup verified '+work.last_cancelled_at.replace('T',' ').slice(0,19)+' UTC.';
                row.append(line);
            }
            const issue=inv?.issue||work?.issue||work?.archive_issue;
            if(issue) {const line=document.createElement('p');line.className='muted';line.textContent=issue;row.append(line);}
            const buttons=document.createElement('div');buttons.className='hub-controls';
            if(lease) {
                const cancel=controlButton('Cancel current & pause run',
                    {action:'cancel-current',job_id:job.id,lease_id:lease.id},
                    'Cancel the current independent evaluation and pause this run’s evaluation queue? Training continues. An interrupted checkpoint will not be counted as a successful evaluation.');
                cancel.disabled=cancel.disabled||Boolean(lease.evaluator_cancel_requested_at);
                buttons.append(cancel);
            }
            if(lease||hasWork||paused) {
                const pause=controlButton(paused?'Resume run evaluations':'Pause run evaluations',
                    {action:paused?'resume-job':'pause-job',job_id:job.id});
                pause.disabled=pause.disabled||Boolean(lease?.evaluator_cancel_requested_at);
                buttons.append(pause);
            }
            row.append(buttons);mount.append(row);
        }
    }
    function renderBeesEvaluationLibrary(configs) {
        const mount=$('hub-evaluations-library');
        if(!mount)return;
        let panel=$('hub-bees-evaluation-library');
        if(!panel) {
            panel=document.createElement('div');
            panel.id='hub-bees-evaluation-library';
            panel.className='hub-standalone';
            mount.append(panel);
        }
        panel.hidden=project!=='bees_native';
        const available=advertisedEvaluationSuites();
        renderBeesSuiteEditor(configs,mount,available);
        if(panel.hidden)return;
        panel.replaceChildren();
        const title=document.createElement('h3');
        title.textContent='Bees checkpoint evaluations';
        const note=document.createElement('p');
        note.textContent='Evaluate initialized and trained ONNX checkpoints against fixed scripted or frozen model opponents. Local offline evaluators reserve their own CPU and RAM, independently of training. Older or remote workers may still evaluate inside the learner reservation. Results appear in Monitor and Compare.';
        panel.append(title,note);
        const management=document.createElement('div');
        management.id='hub-bees-evaluation-management';
        panel.append(management);
        renderBeesEvaluationManagement();
        for(const id of ['bees_scripted_maps_v1','bees_scripted_coverage_v2','bees_design_v1']) {
            const line=document.createElement('p');
            line.textContent=evaluationSuiteLabel(id,available.get(id))+
                (available.has(id)?' — available':' — no connected adapter advertises this suite');
            panel.append(line);
        }
        for(const config of configs.slice().reverse()) {
            const line=document.createElement('div');
            line.className='hub-controls';
            const params=config.parameters||{};
            const status=document.createElement('span');
            status.textContent=config.name+' · revision '+config.revision+' · '+
                (params.evaluation_profile||'off')+' · '+
                (config.evaluation_monitor?'checkpoint monitoring configured':'no checkpoint monitoring');
            line.append(status,button('Configure evaluation in Design',()=>{
                if(editSavedConfiguration(config))selectTab('design');
            }));
            panel.append(line);
        }
        if(!configs.length)panel.append(document.createTextNode('Save a Bees Design configuration first.'));
    }
    function display() {
        if(!state)return;
        const current=primaryProject(project);
        const projects=projectOptions();
        refreshSelectOptions($('hub-project'),
            projects.map(p=>new Option(projectName(p.id),p.id)));
        const fallback=primaryProject(document.documentElement.dataset.hubDefaultProject||'bees');
        project=projects.some(p=>p.id===current)?current:
            projects.some(p=>p.id===fallback)?fallback:projects[0]?.id||fallback;
        $('hub-project').value=project;
        document.documentElement.dataset.hubSelectedProject=project;
        renderJobMetricSelection();
        $('hub-copy-bees-form').hidden=project!=='bees';
        $('hub-config-evaluation').hidden=project==='bees';
        renderEvaluationSuiteChoices();
        displayTinyBrainsProfiles();
        renderDesignEditor();
        $('hub-config-rows').replaceChildren();
        const allConfigs=state.configurations.filter(c=>c.project_id===project);
        const configs=allConfigs.filter(c=>c.active!==false);
        renderBeesEvaluationLibrary(configs);
        renderBeesHistoricalPoolEditor(configs);
        for(const c of allConfigs.slice().reverse()) {
            const tr=document.createElement('tr');
            cell(tr,c.name+(c.active===false?' · Inactive':''));cell(tr,projectName(project));cell(tr,c.revision);
            cell(tr,c.updated_at?.replace('T',' ').slice(0,19)||'');
            const actions=cell(tr,'');
            $('hub-config-rows').append(tr);
            if(c.active!==false)actions.append(button('Edit draft',()=>editSavedConfiguration(c)));
            actions.append(button(c.active===false?'Reactivate':'Deactivate',async()=>{
                const active=c.active===false;
                if(!active&&!confirm('Deactivate "'+c.name+'"? Existing jobs remain intact; new work cannot use this Design until reactivated.'))return;
                try {
                    await action('hub/configurations/active',{configuration_id:c.id,expected_revision:c.revision,active});
                    if(!active&&editing?.id===c.id)resetEditor();
                    feedback('hub-config-message',(active?'Reactivated ':'Deactivated ')+c.name+'.');
                    await reload();
                }catch(error){feedback('hub-config-message',error.message);}
            }));
            actions.append(button('Export design',()=>{
                const content=JSON.stringify(c,null,2)+'\n';
                const url=URL.createObjectURL(new Blob([content],{
                    type:'application/json;charset=utf-8',
                }));
                const link=document.createElement('a');
                const slug=String(c.name||'design').normalize('NFKD')
                    .toLowerCase().replace(/[^a-z0-9]+/g,'-')
                    .replace(/^-+|-+$/g,'').slice(0,80)||'design';
                link.href=url;
                link.download=c.project_id+'-'+slug+'-r'+c.revision+'-design.json';
                document.body.append(link);
                try{link.click();}finally{
                    link.remove();
                    setTimeout(()=>URL.revokeObjectURL(url),1000);
                }
            }));
            if(c.active!==false)actions.append(button('Duplicate',()=>{
                if(!resetEditor())return;
                $('hub-config-name').value=(c.name+' copy').slice(0,100);
                $('hub-config-json').value=JSON.stringify(c.parameters,null,2);
                tinyBrainsThreads.value=c.parameters.threads??'';
                tinyBrainsDevice.value=['cpu','dual'].includes(c.parameters.device)
                    ?c.parameters.device:'';
                setEvaluationEditor(c.evaluation_monitor||c.evaluation_stop,Boolean(c.evaluation_monitor),c.evaluation_monitor?c.evaluation_stop:null);
                syncTinyBrainsEditor(c.parameters);
                renderDesignEditor(true);
                feedback('hub-config-message','Duplicated into a new unsaved draft. Select Save draft to retain it.');
            }));
            const configurationDelete=button('Delete configuration',async()=>{
                if(!confirm('Delete saved configuration "'+c.name+'" revision '+
                    c.revision+' from the Hub? This cannot be undone. Referencing jobs '+
                    'and pending selection plans must be removed first.'))return;
                try {
                    await action('hub/configurations/delete',{
                        configuration_id:c.id,expected_revision:c.revision,
                        confirm_delete:true,
                    });
                    if(editing?.id===c.id)resetEditor();
                    feedback('hub-config-message','Deleted configuration '+c.name+'.');
                    await reload();
                }catch(error){feedback('hub-config-message',error.message);}
            });
            configurationDelete.className='danger';
            configurationDelete.title='Removes only this saved configuration, never a training job.';
            actions.append(configurationDelete);
            if(project==='bees'&&c.active!==false) {
                actions.append(button('Queue for Bees',async()=>{
                    if(!confirm('Freeze and queue "'+c.name+'"? Training will not start until the queue is armed.'))return;
                    try {
                        await action('queue',c.parameters);
                        feedback('hub-config-message','Queued '+c.name+' via the existing Bees manager.');
                        selectTab('train');
                        if(typeof refresh==='function')await refresh();
                    }catch(e){feedback('hub-config-message',e.message);}
                }));
                actions.append(button('Load into training form',()=>{
                    try { populateBeesForm(c.parameters);selectTab('train');}
                    catch(e){feedback('hub-config-message',e.message);}
                }));
            }
        }
        if(!allConfigs.length) {
            const tr=document.createElement('tr');
            cell(tr,'No saved configurations.').colSpan=5;
            $('hub-config-rows').append(tr);
        }
        const jobSelect=$('hub-job-configuration');
        const former=jobSelect.value;
        const frozen=former.startsWith('frozen-job:')
            ?selectedTrainConfiguration():null;
        refreshSelectOptions(jobSelect,[
            ...configs.map(c=>new Option(c.name+' · revision '+c.revision,c.id)),
            ...(frozen?[new Option(frozen.name+' · frozen job '+frozen.sourceJob.id.slice(0,8),frozen.id)]:[]),
        ]);
        if(configs.some(c=>c.id===former)||frozen)jobSelect.value=former;
        else if(former.startsWith('frozen-job:'))jobSelect.selectedIndex=-1;
        // The Train capability list belongs to this saved revision, not to
        // whichever project/configuration was selected on the previous render.
        renderJobMetricSelection();
        const predecessorSelect=$('hub-job-predecessor');
        const previousParent=predecessorSelect.value;
        const successors=new Set((state.jobs||[])
            .filter(j=>{
                if(j.status==='cancelled')return false;
                if(j.status==='failed'&&j.prelaunch_absence_verified===true&&
                    j.capacity_released_at&&
                    !(state.jobs||[]).some(child=>child.status!=='cancelled'&&
                        (child.continuation_of_job_id===j.id||child.after_job_id===j.id)))
                    return false;
                return Boolean(j.continuation_of_job_id||j.after_job_id);
            })
            .map(j=>j.continuation_of_job_id||j.after_job_id));
        const availableParents=(state.jobs||[]).filter(j=>
            ['tinybrains','courier','bees_native'].includes(project)&&j.project_id===project&&
            (!successors.has(j.id)||(Boolean(j.capacity_released_at)&&
                /^[a-f0-9]{64}$/.test(String(j.checkpoint_model_sha256||''))&&
                (j.status==='finished'&&j.checkpoint_ready_verified===true||
                 j.project_id==='bees_native'&&(
                    j.status==='stopped'&&j.checkpoint_stop_verified===true||
                    j.status==='failed'&&j.checkpoint_recovery_verified===true))))&&(
                j.assigned_machine_id&&j.dispatch_id&&(
                    (j.status==='finished'&&
                        (j.checkpoint_ready_verified===true||
                         j.project_id!=='bees_native'&&
                            j.checkpoint_proof_required!==true))||
                    (j.status==='stopped'&&
                        j.checkpoint_stop_verified===true&&j.capacity_released_at)||
                    (j.project_id==='bees_native'&&j.status==='failed'&&
                        j.checkpoint_recovery_verified===true&&j.capacity_released_at)||
                    ['start_requested','launch_requested','running'].includes(j.status))||
                ['waiting_adapter','waiting_predecessor'].includes(j.status)));
        refreshSelectOptions(predecessorSelect, [
            new Option('New experiment (no predecessor)',''),
            ...availableParents.map(j=>new Option(
                (j.run_name||j.configuration_name)+' · '+j.status+
                (j.checkpoint_ready_verified===true||
                    j.checkpoint_stop_verified===true||j.checkpoint_recovery_verified===true?' · checkpoint verified':
                    j.status==='finished'&&j.checkpoint_proof_required!==true
                        ?' · legacy checkpoint verified at Start':'')+
                (!j.capacity_released_at?' · stage will wait':'')+' on '+
                (state.machines.find(m=>m.id===(j.assigned_machine_id||
                    j.continuation_machine_id))?.name||
                    j.assigned_machine_id||j.continuation_machine_id||
                    'machine not assigned yet')+
                ' · '+j.id.slice(-8),j.id))]);
        if(availableParents.some(j=>j.id===previousParent))
            predecessorSelect.value=previousParent;
        renderCurriculumChoice();
        const sequenceRows=sequenceRowsForJobs(state.jobs||[]);
        $('hub-sequence-overview-panel').hidden=project==='bees'||
            !sequenceRows.length;
        $('hub-sequence-message').hidden=project==='bees';
        const sequenceTable=$('hub-sequence-overview-rows');
        sequenceTable.replaceChildren();
        for(const summary of sequenceRows) {
            const tr=document.createElement('tr');
            cell(tr,summary.root.project_id+' · '+
                summary.root.configuration_name+' · '+
                summary.root.id.slice(-8));
            cell(tr,summary.chain.map(job=>
                (job.continuation_of_job_id
                    ?job.continuation_mode==='curriculum'?'Curriculum ':'Resume '
                    :job.after_job_id?'Fresh ':'')+
                job.project_id+' / '+job.configuration_name.slice(0,28))
                .join(' → '));
            const position=summary.chain.indexOf(summary.current)+1;
            cell(tr,position+' of '+summary.chain.length+
                ' · '+summary.current.project_id+
                ' · '+summary.current.status);
            cell(tr,summary.completed+' of '+summary.chain.length+
                ' stages completed and capacity released');
            cell(tr,summary.reason);
            const actions=cell(tr,'');
            const future=summary.chain.slice(position);
            const futureProbeHold=future.some(job=>job.gpu_qualification?.holds_claim);
            if(summary.canCancel&&future.length&&!futureProbeHold&&future.every(job=>
                !job.dispatch_id&&(job.status==='waiting_adapter'||
                    job.status==='waiting_predecessor'&&!job.lease_id))) {
                actions.append(button('Cancel future queued jobs',async()=>{
                    if(!confirm('Cancel '+future.length+' unstarted future jobs across '+
                        [...new Set(future.map(job=>job.project_id))].join(', ')+
                        '? The current job '+summary.current.configuration_name+
                        ' will not be stopped. Claims for cancelled unstarted jobs will be released.'))return;
                    try {
                        const result=await action('hub/jobs/cancel-future',{
                            after_job_id:summary.current.id,confirm_cancel:true,
                            expected_job_ids:future.map(job=>job.id),
                        });
                        feedback('hub-sequence-message',
                            'Cancelled '+result.cancelled_count+
                            ' future queued jobs. Current native jobs were not stopped.');
                        await reload();
                    }catch(error){
                        await reload();
                        feedback('hub-sequence-message',String(error.message||error));
                    }
                }));
            }else if(future.length&&summary.canCancel) {
                actions.textContent=futureProbeHold
                    ?'A downstream GPU probe still holds its claim.'
                    :'A downstream job has started or needs inspection.';
            }
            sequenceTable.append(tr);
        }
        const pipeline=$('hub-pipeline-panel');
        pipeline.hidden=['bees','ants'].includes(project);
        const kind=$('hub-pipeline-kind'),oldKind=kind.value;
        refreshSelectOptions(kind, [
            new Option('Fresh jobs in sequence (wait for predecessor)','independent'),
            new Option('Independent trials (can run concurrently)','batch'),
            ...(['tinybrains','courier','bees_native'].includes(project)
                ?[new Option('Checkpoint continuation (sequential, inherited optimizer)','continuation')]
                :[])]);
        if(pipelineKindProject===project&&
            ['independent','batch','continuation'].includes(oldKind)&&
            (oldKind!=='continuation'||['tinybrains','courier','bees_native'].includes(project)))
            kind.value=oldKind;
        else kind.value=['tinybrains','courier','bees_native'].includes(project)?'batch':'independent';
        pipelineKindProject=project;
        const checkpointPipeline=['tinybrains','courier','bees_native'].includes(project)&&kind.value==='continuation';
        const trialBatch=kind.value==='batch';
        $('hub-pipeline-add').textContent=trialBatch?'Add trial':'Add stage';
        $('hub-pipeline-queue').textContent=trialBatch?'Queue all trials':'Queue entire pipeline';
        $('hub-pipeline-title').textContent=checkpointPipeline
            ?'Prequeue checkpoint-continuation stages'
            :trialBatch?'Queue independent trials together':'Queue fresh project jobs in sequence';
        $('hub-pipeline-description').textContent=checkpointPipeline
            ?'Two to sixteen stages on the original worker. Bees preserves the Unity executable, learner runtime, trainer and random seed while resuming the optimizer; training step targets may increase. Courier curriculum stages may change compatible environment settings. Every stage requires a verified durable checkpoint and released capacity. Manual Stops and failures hold queued successors for review.'
            :trialBatch?'Two to sixteen fresh jobs with separate artifact lineages. Select saved configurations for each seed or parameter variant. The jobs are eligible independently as qualified capacity becomes available.':
                'Two to sixteen fresh, independent jobs from any non-Bees project. Each job gets its own artifact lineage and may use a different machine. No checkpoint, optimizer or qualification result is inherited. A verified finish or an evaluation-driven Stop can advance the next job after capacity release. Manual Stops and failures do not advance. Queueing never starts training.';
        $('hub-pipeline-predecessor-label').textContent=checkpointPipeline
            ?'Continue an existing job (optional)'
            :'Run after an existing native job (optional)';
        const pipelinePredecessor=$('hub-pipeline-predecessor');
        pipelinePredecessor.closest('label').hidden=trialBatch;
        const formerPipelineParent=pipelinePredecessor.value;
        const retiredParents=new Set((state.jobs||[]).filter(j=>
            j.project_id==='ants').map(j=>j.id));
        const sequenceParents=trialBatch?[]:checkpointPipeline?availableParents:
            (state.jobs||[]).filter(j=>{
                if(!isExperimentProject(j.project_id)||['bees','ants'].includes(j.project_id)||
                    retiredParents.has(j.after_job_id)||successors.has(j.id))
                    return false;
                const queued=['waiting_adapter','waiting_predecessor',
                    'start_requested','launch_requested','running'].includes(j.status);
                const completed=j.independent_sequence_complete===true&&
                    Boolean(j.dispatch_id&&j.assigned_machine_id&&j.execution_updated_at);
                return queued||completed;
            });
        refreshSelectOptions(pipelinePredecessor, [
            new Option(checkpointPipeline?'New experiment (no predecessor)':
                'New independent sequence (no predecessor)',''),
            ...sequenceParents.map(j=>new Option(
                (checkpointPipeline?'':projectName(j.project_id)+' · ')+
                    (j.run_name||j.configuration_name)+' · '+j.status+' · '+j.id.slice(-8),
                j.id))]);
        if(sequenceParents.some(j=>j.id===formerPipelineParent))
            pipelinePredecessor.value=formerPipelineParent;
        if(project!=='bees') {
            if(!$('hub-pipeline-rows').children.length) {
                addPipelineStage();
                addPipelineStage();
            }
            renderPipelineStages();
            if(!$('hub-resource-bundle-rows').children.length) {
                addResourceBundleMember();
                addResourceBundleMember();
            }
            renderResourceBundleMembers();
        }
        renderBeesWanGroup();
        $('hub-job-queue').disabled=['bees','ants'].includes(project)||!configs.length;
        const previousMachine=$('hub-job-machine').value;
        refreshSelectOptions($('hub-job-machine'), [new Option('Automatic best fit',''),
            ...state.machines.filter(m=>m.status==='connected')
                .map(m=>new Option(m.name+' ('+m.id+')',m.id))]);
        if(state.machines.some(m=>m.id===previousMachine&&m.status==='connected'))
            $('hub-job-machine').value=previousMachine;
        renderDistributedGroup();
        const records=(state.jobs||[]).filter(j=>j.project_id===project||
            roleParents.get(j.project_id)===project);
        $('hub-job-allocate-all').disabled=['bees','ants'].includes(project)||
            !records.some(j=>j.project_id===project&&j.status==='waiting_adapter'&&!j.lease_id);
        $('hub-global-allocate').disabled=!(state.jobs||[]).some(j=>
            j.adapter==='unconfigured'&&j.status==='waiting_adapter'&&!j.lease_id);
        const automation=state.automation||{enabled:false,machine_ids:[]};
        const automationOptions=$('hub-automation-machines');
        const selectedAutomation=new Set([
            ...automationOptions.querySelectorAll('input:checked')
        ].map(input=>input.value));
        if(automation.enabled)
            for(const id of automation.machine_ids)selectedAutomation.add(id);
        const automationCandidates=state.machines.filter(m=>
            m.status==='connected'&&m.local_executor_enabled&&
            m.native_preflight_passed&&m.installed_projects?.length&&
            (m.agent_platform==='win32'||m.agent_platform==='linux'&&
                m.execution_capabilities?.cgroup_v2_detected===true&&
                ['cpu','memory'].every(c=>
                    m.execution_capabilities?.cgroup_controllers.includes(c))));
        automationOptions.replaceChildren();
        for(const machine of automationCandidates) {
            const label=document.createElement('label');
            const input=document.createElement('input');
            input.type='checkbox';input.value=machine.id;
            input.checked=selectedAutomation.has(machine.id);
            label.append(input,document.createTextNode(' '+machine.name+
                ' ('+machine.id+') · '+machine.agent_platform+
                ' · adapters: '+machine.installed_projects.join(', ')));
            automationOptions.append(label);
        }
        if(!automationCandidates.length)
            automationOptions.textContent='No connected native-capable machines with a passing preflight.';
        const pendingRecovery=automation.restart_rearm_pending===true;
        $('hub-automation-arm').disabled=automation.enabled||pendingRecovery||
            !automationCandidates.length;
        $('hub-automation-disarm').disabled=!automation.enabled&&!pendingRecovery;
        for(const id of ['hub-automation-adopt-running',
            'hub-automation-resume-after-restart','hub-automation-rebalance',
            'hub-automation-gpu','hub-automation-gpu-claim',
            'hub-automation-gpu-probe'])
            $(id).disabled=automation.enabled||pendingRecovery;
        if(automation.enabled) {
            $('hub-automation-resume-after-restart').checked=
                automation.resume_after_restart===true&&automation.resume_after_agent_restart===true;
            $('hub-automation-rebalance').checked=automation.rebalance_queued===true;
            $('hub-automation-gpu').checked=automation.start_qualified_gpu===true;
            $('hub-automation-gpu-claim').checked=automation.claim_exclusive_gpu===true;
            $('hub-automation-gpu-probe').checked=automation.probe_exclusive_gpu===true;
        }
        feedback('hub-automation-status',
            (automation.enabled?'Armed for '+automation.machine_ids.join(', '):
                pendingRecovery?'Awaiting restart reconciliation':'Disarmed')+
            (automation.resume_after_restart&&!automation.resume_after_agent_restart
                ?' · Saved permission covers coordinator restarts only; disarm and re-arm to include agent recovery.':'')+
            (automation.last_action?' · '+automation.last_action:'')+
            (automation.last_transition_at?' · Last change '+
                new Date(automation.last_transition_at).toLocaleString():'')+
            (automation.waiting_reason?' · '+automation.waiting_reason:'')+
            (automation.last_error?' · REQUIRES REVIEW: '+automation.last_error:''));
        $('hub-job-rows').replaceChildren();
        const retainedJobIds=new Set((state.jobs||[]).map(job=>job.id));
        for(const id of runLogExportControls.keys())
            if(!retainedJobIds.has(id))runLogExportControls.delete(id);
        const displayedTrialBatches=new Set();
        for(const j of hubVisibleJobs(records,50)) {
            const tr=document.createElement('tr');
            const actorLearner=j.project_id==='bees_rollout'
                ?state.jobs.find(job=>job.id===j.frozen_parameters?.learner_job_id):null;
            const nameCell=cell(tr,projectJobLabel(j)+trialBatchLabel(j));
            if(actorLearner)nameCell.append(Object.assign(document.createElement('div'),{
                className:'hub-secondary',textContent:'Learner: '+(actorLearner.run_name||actorLearner.configuration_name)+
                    ' · curriculum revision '+actorLearner.configuration_revision}));
            cell(tr,actorLearner?j.configuration_revision+' (actor)':j.configuration_revision);
            const provenanceLease=state.reservations.find(l=>l.id===j.lease_id);
            const linked=provenanceLease&&
                ['offered','acknowledged'].includes(provenanceLease.status)
                ?provenanceLease:null;
            const machine=state.machines.find(m=>m.id===j.assigned_machine_id);
            const labels={
                start_requested:'Start requested',launch_requested:'Starting',
                running:'Running (native verified)',
                waiting_predecessor:'Waiting for predecessor',
                stop_requested:'Stop requested',finished:'Finished',
                failed:'Failed',stopped:'Stopped',unverified:'Needs inspection',
                cancelled:'Cancelled',
            };
            const live=j.live_execution;
            const usage=live && j.status==='running' ?
                ' · '+(live.memory_current_mb==null?'RAM ?':live.memory_current_mb+' MiB RAM')+
                (live.cpu_time_ns==null?'':' · '+Math.round(live.cpu_time_ns/1e9)+' CPU seconds')+
                (Number.isFinite(live.cpu_cores_used)
                    ?' · '+live.cpu_cores_used.toFixed(2)+' average CPU cores':'')
                :'';
            const lineage=j.continuation_of_job_id
                ?(j.continuation_mode==='curriculum'
                    ?' · Curriculum from ':' · Resumes ')+(state.jobs.find(p=>
                    p.id===j.continuation_of_job_id)?.configuration_name||
                    'prior experiment')+' on original machine'
                :j.after_job_id
                    ?' · Runs independently after '+(state.jobs.find(p=>
                        p.id===j.after_job_id)?.configuration_name||'prior job')
                    :'';
            const parent=state.jobs.find(p=>
                p.id===(j.continuation_of_job_id||j.after_job_id));
            const waitingOnParent=j.status==='waiting_predecessor'
                ?'Prequeued · No capacity claim · '+
                    (j.predecessor_wait?.reason||
                        'Awaiting predecessor '+(parent?.status||'unknown'))
                :null;
            const status=waitingOnParent||(
                j.status==='waiting_adapter'
                    ?linked?('Hub budget claim on '+linked.machine_id+' · '+
                        (linked.receipt_fresh?'Receipt fresh':linked.status)+
                        ' · Not started')
                        :'Waiting for trusted adapter · No claim'
                    :nativeJobLabel(j,labels[j.status]||j.status)+usage)+
                    (j.capacity_released_at?' · Capacity released':'')+
                    (machine?.status==='offline'?' · Agent offline':'');
            const proof=j.gpu_qualification;
            const probeHoldsClaim=proof?.holds_claim===true;
            const gpuProof=proof
                ?proof.cleanup_required?' · GPU probe cleanup needs verification'
                :proof.status==='requested'
                    ?proof.automation_paused?' · Automatic GPU access probe suspended'
                        :' · GPU access probe requested (no training)'
                    :proof.status==='verified'
                        ?proof.current
                            ?' · GPU device access probe passed this agent session'
                            :' · GPU device probe previously passed, now stale'
                        :proof.status==='cancelled'
                            ?' · GPU device probe cancelled'
                            :proof.status==='stale'
                                ?' · GPU device access proof invalidated by hardware change'
                                :proof.cleanup_only?' · GPU probe cleanup verified'
                                    :' · GPU device access probe rejected'
                :'';
            const detail=j.execution_diagnostic?' · '+j.execution_diagnostic:'';
            const readiness=j.native_start_readiness;
            const readinessText=readiness
                ?readiness.eligible
                    ?' · '+readiness.reason
                    :' · Start blocked: '+readiness.reason
                :'';
            const hasSuccessor=(state.jobs||[]).some(x=>
                (x.continuation_of_job_id===j.id||x.after_job_id===j.id)&&
                x.status!=='cancelled');
            const promoted=j.candidate_selection
                ?' · Selected winner '+j.candidate_selection.winner_job_id.slice(-8)+
                    ' · pinned evaluated model '+j.candidate_selection.checkpoint_sha256.slice(0,12)
                :'';
            const checkpointRecovery=j.checkpoint_recovery_verified===true
                ?' · Recovered checkpoint at step '+Number(j.checkpoint_recovered_step).toLocaleString()
                :j.checkpoint_reinspected_at?' · Resumable checkpoint reverified'
                :j.checkpoint_reinspection_requested_at?' · Checkpoint recheck pending'
                :j.checkpoint_recovery_error?' · Recovery unavailable: '+j.checkpoint_recovery_error:'';
            const noTrainer=j.prelaunch_absence_verified===true
                ?' · No trainer started':'';
            const courierGroup=j.project_id==='courier'&&
                j.distributed_courier_managed===true;
            const groupWorkers=courierGroup||j.project_id==='tinybrains'&&
                j.distributed_rollout_managed===true
                ?state.jobs.filter(worker=>
                    worker.project_id===(courierGroup?'courier_lineage':'tinybrains_rollout')&&
                    worker.frozen_parameters?.learner_job_id===j.id):[];
            const scheduledGroup=(state.distributed_group_plans||[])
                .filter(plan=>plan.learner_job_id===j.id).at(-1);
            const unresolvedScheduledGroup=scheduledGroup&&
                ['pending','needs_review'].includes(scheduledGroup.status);
            const distributedLaunch=(state.distributed_launches||[]).find(launch=>
                launch.learner_job_id===j.id&&launch.status==='pending');
            const launchText=distributedLaunch
                ?' · Coordinated Start '+distributedLaunch.status+
                    (distributedLaunch.recovery_pending?' (coordinator restart recovery)':'')+
                    ': '+distributedLaunch.reason
                :'';
            const scheduleText=scheduledGroup
                ?' · Group scheduled Start '+scheduledGroup.status+
                    (scheduledGroup.recovery_pending?' (restart reconciliation)':'')+
                    ': '+scheduledGroup.reason
                :'';
            const abortText=j.distributed_abort_requested_at
                ?' · Startup abort requested: native collector shutdown and verified claim release pending'
                :'';
            const distributedSummary=groupWorkers.length
                ?' · Distributed '+(courierGroup?'PPO lineages':'collectors')+': '+groupWorkers.map(worker=>
                    (courierGroup?'slot '+worker.frozen_parameters?.slot+' @ ':'')+
                    (worker.assigned_machine_id||'unassigned')+' '+worker.status+
                    (worker.capacity_released_at?' (released)':'')).join('; ')
                :'';
            const bundleLabel=j.resource_bundle
                ?' · Resource bundle '+j.resource_bundle.id.slice(-8)+
                    ' ('+j.resource_bundle.index+'/'+j.resource_bundle.size+')'
                :'';
            const statusCell=cell(tr,'');
            statusCell.append(recordHeading(labels[j.status]||j.status));
            const statusBrief=document.createElement('div');
            statusBrief.className='hub-secondary';
            statusBrief.textContent=waitingOnParent||
                (readiness&&!readiness.eligible?'Start blocked: '+readiness.reason:status);
            statusCell.append(statusBrief);
            if(proof&&j.status==='waiting_adapter') {
                const probeStatus=document.createElement('div');
                probeStatus.className='hub-secondary';
                const description=machine?.design_catalog?.bees_native?.docker_gpu_start===true&&
                    j.project_id==='bees_native'&&proof.status==='rejected'&&!proof.cleanup_required
                    ?'Previous GPU probe rejected (Docker will verify again at Start)'
                    :gpuProof.replace(/^ · /,'');
                probeStatus.textContent=description+
                    (proof.status==='requested'&&!proof.automation_paused
                        ?proof.first_offered_at?' · Awaiting worker result':' · Awaiting worker dispatch'
                        :proof.diagnostic?' — '+proof.diagnostic:'');
                statusCell.append(probeStatus);
            }
            const fullStatus=status+lineage+promoted+gpuProof+readinessText+
                checkpointRecovery+noTrainer+distributedSummary+launchText+scheduleText+
                abortText+bundleLabel+
                (hasSuccessor&&['waiting_adapter','waiting_predecessor'].includes(j.status)
                    ?' · Cancel downstream stage first':'')+
                (detail?' · '+detail:'')+
                (j.status_reason?' · '+j.status_reason:'');
            if(fullStatus!==statusBrief.textContent)
                statusCell.append(recordDetail('job-status:'+j.id,
                    'Full status and eligibility',fullStatus));

            statusCell.title=proof?.diagnostic||
                readiness?.reason||detail||j.status_reason||status;
            const pinnedGpuDevices=(provenanceLease?.gpu_bindings||[])
                .map(binding=>{
                    const physical=(machine?.observed_gpus||[])
                        .find(device=>device.pci_address===binding.pci_address);
                    const description=binding.id+' @ '+binding.pci_address;
                    const observed=physical?.used_vram_mb;
                    return description+(observed==null?''
                        :' · '+observed+' MiB host GPU used')+
                        (physical?.gpu_busy_pct==null?''
                            :' · '+physical.gpu_busy_pct+'% host GPU busy')+
                        (physical?.power_w==null?''
                            :' · '+physical.power_w+' W host GPU')+
                        (physical?.temperature_c==null?''
                            :' · '+physical.temperature_c+'°C GPU')+
                        (physical?.hotspot_temperature_c==null?''
                            :' · '+physical.hotspot_temperature_c+'°C hotspot');
                });
            const resourceText=j.resources.cpus+' CPU / '+j.resources.ram_mb+
                ' MiB / '+j.resources.gpu_count+' GPUs'+
                (j.resources.gpu_count
                    ?' ('+j.resources.gpu_mode+
                        (j.resources.gpu_mode==='shared'
                            ?' · '+j.resources.gpu_vram_mb+' MiB PyTorch budget / '+
                                j.resources.gpu_compute_pct+'% advisory compute':'')+
                        (pinnedGpuDevices.length?' · '+pinnedGpuDevices.join(', '):' · awaiting binding')+')'
                    :'');
            const resourceCell=cell(tr,'');
            resourceCell.append(recordHeading(j.resources.cpus+' CPU · '+
                j.resources.ram_mb.toLocaleString()+' MiB RAM · '+
                j.resources.gpu_count+' GPU'+(j.resources.gpu_count===1?'':'s')));
            if(j.resources.gpu_count) {
                const allocation=document.createElement('div');
                allocation.className='hub-secondary';
                allocation.textContent='GPU '+j.resources.gpu_mode+
                    (j.resources.gpu_mode==='shared'
                        ?' · '+j.resources.gpu_vram_mb+' MiB VRAM budget / '+
                            j.resources.gpu_compute_pct+'% advisory compute':'');
                resourceCell.append(allocation,recordDetail('job-gpu:'+j.id,
                    'GPU bindings and host observations',resourceText));
            }
            if(j.resources.gpu_count)
                resourceCell.title='GPU budget reservations and observed host telemetry are separate. Shared Windows PyTorch limits do not enforce GPU compute time or non-PyTorch memory.';
            const policy=j.evaluation_monitor||j.evaluation_stop;
            const monitoring=Boolean(j.evaluation_monitor);
            const multi=policy?.all_of||null;
            const evidence=j.evaluation_stop_evidence||j.last_evaluation;
            const cohort=j.evaluation_candidates?.[0];
            const gateSummary=multi?multi.map((rule,index)=>{
                const receipt=j.evaluation_stop_evidence?.all_of?.[index]||
                    cohort?.receipts?.[rule.suite_id];
                const stopRule=(j.evaluation_stop?.all_of||
                    [j.evaluation_stop].filter(Boolean))
                    .find(candidate=>candidate.suite_id===rule.suite_id);
                const met=Boolean(receipt&&stopRule&&
                    receipt.trials>=stopRule.min_trials&&
                    receipt.successes/receipt.trials>=stopRule.min_success_rate);
                return rule.suite_id+': '+(receipt
                    ?receipt.successes+'/'+receipt.trials+
                        (monitoring?(j.evaluation_stop
                            ?met?' stop target met':' below stop target'
                            :' recorded'):met?' passed':' below target')
                    :'pending');
            }).join(' · '):null;
            const evaluation=policy
                ?multi
                    ?' · '+(monitoring?(j.evaluation_stop?'Monitoring suites with optional Stop':'Monitoring suites'):'Benchmark gates')+
                        ' ('+multi.length+' suites'+
                        (monitoring&&!j.evaluation_stop&&
                            new Set(multi.map(rule=>JSON.stringify([
                                rule.every_n_checkpoints||
                                    policy.every_n_checkpoints||1,
                                rule.min_minutes_between_evaluations||
                                    policy.min_minutes_between_evaluations||null,
                            ]))).size>1
                            ?', independently scheduled':', same checkpoint')+'): '+
                        gateSummary+(j.evaluation_stop_evidence?' · Stop authorized':'')+
                        (j.live_execution?.evaluation_issue?' · '+j.live_execution.evaluation_issue:'')
                    :' · Evaluation '+policy.suite_id+': '+(evidence
                        ?evidence.successes+'/'+evidence.trials+' successes'+
                            (monitoring?(j.evaluation_stop?' · monitoring with success-based Stop':' · monitoring only'):
                                j.evaluation_stop_evidence?' · stop target met':' · target not met')
                        :'awaiting evidence')+
                        (j.live_execution?.evaluation_issue?' · '+j.live_execution.evaluation_issue:'')
                :'';
            const requiredSuites=multi||[policy].filter(Boolean);
            const advertised=machine?.evaluation_suites?.[j.project_id]||[];
            const evaluatorServices=(machine?.evaluator_services||[])
                .filter(service=>service.project===j.project_id);
            const schedulerIssue=machine?.evaluator_service_issue||null;
            const serviceFailures=evaluatorServices.filter(service=>
                service.last_result==='failed'||service.service_state==='failed'||
                service.scheduler_state==='inactive');
            const serviceHealth=serviceFailures.length
                ?' · Evaluator service attention: '+serviceFailures.map(service=>
                    service.unit+' ('+service.service_state+', scheduler '+
                    service.scheduler_state+', last result '+service.last_result+')')
                    .join('; ')
                :evaluatorServices.some(service=>service.scheduler_state==='active'||
                    service.service_state==='running')
                    ?' · Evaluator scheduler observed (not proof of completed evaluations)'
                    :evaluatorServices.length
                        ?' · Evaluator services observed; none confirmed scheduled'
                        :schedulerIssue
                            ?' · Evaluator scheduler status unavailable: '+schedulerIssue
                            :' · No matching evaluator scheduler observed';
            const availability=!policy?'':!j.assigned_machine_id
                ?' · Evaluator: awaiting assigned machine'
                :machine?.status!=='connected'
                    ?' · Evaluator: agent '+(machine?.status||'unavailable')
                    :!machine.local_executor_enabled
                        ?' · Evaluator: native adapter unavailable'
                        :requiredSuites.some(rule=>!advertised.includes(rule.suite_id))
                            ?' · Evaluator: suite reader unavailable ('+
                                requiredSuites.filter(rule=>
                                    !advertised.includes(rule.suite_id))
                                    .map(rule=>rule.suite_id).join(', ')+')'
                            :' · Evaluator: suite reader advertised'+serviceHealth;
            const regressionSignals=comparisonProject===project
                ?comparisonData?.evaluation_regressions?.filter(row=>row.job_id===j.id)||[]
                :[];
            const regressionText=j.evaluation_regression_stop_evidence
                ?' · Verified regression Stop requested on '+j.evaluation_regression_stop_evidence.suite_id+
                    ' (not promotion authority)'
                :regressionSignals.some(row=>row.status==='regressed')
                    ?' · Independent evaluation regression detected (inspect details)'
                    :'';
            const learningCell=cell(tr,'');
            const progress=j.live_execution?.progress||j.final_progress;
            const update=progress?.steps_completed;
            const rate=progress?.metrics?.ant_decisions_per_second?.value;
            const winRate=progress?.metrics?.training_win_rate?.value;
            const measuredProgress=[
                Number.isSafeInteger(update)?'Update / step '+update.toLocaleString():null,
                Number.isFinite(rate)?rate.toFixed(1)+' decisions/s':null,
                Number.isFinite(winRate)?(winRate*100).toFixed(1)+'% wins':null,
            ].filter(Boolean);
            learningCell.append(recordHeading(measuredProgress.join(' · ')||
                'No progress reported'));
            const curriculumSummary=hubBeesCurriculumSummary(j,update);
            if(curriculumSummary)learningCell.append(recordHeading(curriculumSummary));
            const energyDetail=energyUsageDetail(j);
            if(energyDetail)learningCell.append(energyDetail);
            appendBeesOpponentControls(learningCell,j);
            const fullLearning=learningSummary(j)+evaluation+availability+regressionText;
            if(fullLearning&&fullLearning!=='—')
                learningCell.append(recordDetail('job-progress:'+j.id,
                    'Training, evaluation and diagnostics',fullLearning));
            if(policy) {
                const details=document.createElement('details');
                persistDetailsOpen(details,'job-evaluations:'+j.id);
                const summary=document.createElement('summary');
                summary.textContent='Evaluation receipts and next eligibility';
                details.append(summary);
                const fromArchive=comparisonProject===project
                    ?comparisonData?.evaluations?.find(sample=>sample.job_id===j.id)
                        ?.points||[]:[];
                // The full append-only archive backs Compare. Before it is
                // loaded, the bounded registry cohort still supplies a
                // useful last receipt without claiming complete history.
                const fromCandidates=(j.evaluation_candidates||[]).slice().reverse()
                    .flatMap(item=>Object.values(item.receipts||{}));
                const known=new Map();
                for(const rule of requiredSuites) {
                    const archived=hubLatestEvaluatedReceipt(j,rule,fromArchive);
                    const cached=hubLatestEvaluatedReceipt(j,rule,
                        [...fromCandidates,j.last_evaluation]);
                    if(archived||cached)
                        known.set(rule.suite_id,archived||cached);
                }
                const description=document.createElement('p');
                description.textContent='Evaluator machine: '+
                    (machine?.name||j.assigned_machine_id||'unassigned')+
                    ' · '+(monitoring?'Periodic monitoring':'Stop-gated evaluation')+
                    (monitoring&&j.evaluation_stop?' with optional success Stop':'')+
                    (monitoring&&j.evaluation_monitor.min_minutes_between_evaluations
                        ?' · at least '+j.evaluation_monitor.min_minutes_between_evaluations+
                            ' minutes between completed evaluations':'')+
                    (monitoring&&j.evaluation_monitor.include_final===false
                        ?' · final checkpoint evaluation disabled':'');
                details.append(description);
                const statusLine=document.createElement('p');
                statusLine.textContent=machine?.status!=='connected'
                    ?'Evaluator service status: machine agent offline or not enrolled.'
                    :evaluatorServices.length
                        ?'Evaluator services (OS observations, not evaluation receipts): '+
                            evaluatorServices.map(service=>service.unit+
                                ' · service '+service.service_state+
                                ' · scheduler '+service.scheduler_state+
                                ' · last poll '+service.last_result+
                                (service.evaluator_cpus!=null&&
                                 service.evaluator_ram_mb!=null
                                    ?' · evaluator ceiling '+service.evaluator_cpus+
                                        ' CPU / '+service.evaluator_ram_mb+' MiB RAM':'')+
                                (service.last_finished_at
                                    ?' at '+service.last_finished_at:'')+
                                (service.last_exit_code!==null
                                    ?' · exit '+service.last_exit_code:'')+
                                (service.diagnostic?' · '+service.diagnostic:'')).join(' | ')
                        :schedulerIssue
                            ?'Evaluator scheduler probe unavailable: '+schedulerIssue
                            :'No OS scheduler was observed for this project. A suite reader alone does not verify evaluation execution.';
                if(machine?.status==='connected'&&
                    machine.evaluator_service_checked_at)
                    statusLine.textContent+=' · last service-health check '+
                        machine.evaluator_service_checked_at;
                details.append(statusLine);
                const archivedIssues=comparisonProject===project
                    ?comparisonData?.evaluation_diagnostics?.find(row=>
                        row.job_id===j.id)?.events||[]:[];
                if(archivedIssues.length) {
                    const historyLine=document.createElement('p');
                    historyLine.textContent='Archived evaluator diagnostics '+
                        '(never measured match outcomes): '+
                        archivedIssues.slice(-5).map(row=>
                            row.observed_at+' · '+(row.suite_id||'suite unspecified')+
                            (row.evaluation_status==='failed'
                                ?' · failed attempt on checkpoint '+row.checkpoint_sha256+
                                    (Number.isSafeInteger(row.steps_completed)
                                        ?' at update '+row.steps_completed:'')+
                                    ' · frozen suite SHA-256 '+row.suite_sha256+
                                    (row.runtime_sha256
                                        ?' · runtime SHA-256 '+row.runtime_sha256:'')+
                                    ' · attempted '+row.attempted_at+
                                    ': '+row.reason
                                :' · receipt unavailable: '+row.issue)).join(' | ');
                    details.append(historyLine);
                }
                const unresolved=comparisonProject===project
                    ?comparisonData?.evaluation_open_diagnostics?.find(row=>
                        row.job_id===j.id):null;
                if(unresolved?.events?.length) {
                    const notice=document.createElement('p');
                    notice.textContent='Unresolved evaluator issues (not model scores): '+
                        unresolved.events.slice(-8).map(row=>
                            (row.suite_id||'unknown suite')+
                            (row.evaluation_status==='failed'
                                ?' · checkpoint '+row.checkpoint_sha256+
                                    ' failed: '+row.reason
                                :' · receipt unavailable: '+row.issue)).join(' | ')+
                        (unresolved.total_open>8
                            ?' | '+(unresolved.total_open-8)+
                                ' additional issue(s) in the complete archive':'');
                    details.append(notice);
                }
                if(monitoring&&j.evaluation_monitor.regression_alert) {
                    const info=document.createElement('p');
                    info.textContent=regressionSignals.length
                        ?'Regression monitoring: '+regressionSignals.map(row=>
                            row.suite_id+' '+row.status+
                            (Number.isFinite(row.drop)
                                ?' (change '+(100*row.drop).toFixed(1)+' percentage points)':'')+
                            '; '+row.reason).join(' | ')
                        :'Regression monitoring configured. Historical analysis requires loaded independent evaluation history.';
                    if(j.evaluation_monitor.regression_alert.stop_on_regression===true)
                        info.textContent+=' · Automatic native Stop enabled only for confirmed independent regression under identical frozen suite and runtime fingerprints.';
                    if(j.evaluation_regression_stop_evidence)
                        info.textContent+=' · Stop evidence: checkpoint '+
                            j.evaluation_regression_stop_evidence.checkpoint_sha256+
                            ', update '+j.evaluation_regression_stop_evidence.steps_completed+
                            ', independent suite '+j.evaluation_regression_stop_evidence.suite_sha256+
                            ', runtime '+j.evaluation_regression_stop_evidence.runtime_sha256+
                            ', absolute decline '+(100*j.evaluation_regression_stop_evidence.drop).toFixed(1)+
                            ' percentage points.';
                    details.append(info);
                }
                const currentUpdate=j.live_execution?.progress?.steps_completed??
                    j.final_progress?.steps_completed;
                const currentValid=Number.isSafeInteger(currentUpdate)&&currentUpdate>=0;
                const beesEvaluation=j.project_id==='bees_native';
                // Bees cadence counts saved checkpoints; progress and receipts
                // count environment steps. Other adapters retain their units.
                const checkpointInterval=beesEvaluation
                    ?j.frozen_parameters?.checkpoint_interval??1048576:1;
                const progressUnit=beesEvaluation?'environment step':'trainer update';
                if(currentValid) {
                    const progressLine=document.createElement('p');
                    progressLine.textContent='Last trainer-reported '+progressUnit+': '+
                        currentUpdate.toLocaleString()+
                        ' · evaluation requires a saved immutable checkpoint; progress by itself is not a runnable checkpoint.';
                    details.append(progressLine);
                }
                for(const rule of requiredSuites) {
                    const receipt=known.get(rule.suite_id);
                    const line=document.createElement('p');
                    const pinned=rule.suite_sha256||
                        j.evaluation_suite_definitions?.[rule.suite_id]||null;
                    const observed=fromArchive.filter(row=>
                        row.suite_id===rule.suite_id);
                    const mismatched=observed.filter(row=>
                        pinned&&row.suite_sha256!==pinned);
                    const comparable=observed.filter(row=>
                        !pinned||row.suite_sha256===pinned);
                    const runtimes=new Set(comparable.map(row=>
                        row.runtime_sha256||'unverified'));
                    if(!receipt) {
                        line.textContent=rule.suite_id+
                            ': no accepted evaluation receipt for the configured suite'+
                            (currentValid?' ('+progressUnit+' '+currentUpdate.toLocaleString()+')':'')+
                            '. '+
                            (monitoring&&j.evaluation_monitor.include_baseline===false
                                ?'First available checkpoint establishes the schedule cursor.'
                                :'Awaiting a checkpoint and compatible evaluator.');
                    }else {
                        const update=receipt.steps_completed;
                        const cadence=rule.every_n_checkpoints||
                            j.evaluation_monitor?.every_n_checkpoints||1;
                        const spacing=checkpointInterval*cadence;
                        const next=Number.isSafeInteger(update)?update+spacing:null;
                        const interval=rule.min_minutes_between_evaluations||
                            j.evaluation_monitor?.min_minutes_between_evaluations;
                        const receiptTime=Date.parse(receipt.evaluated_at||'');
                        const earliest=monitoring&&interval&&
                            Number.isFinite(receiptTime)
                            ?receiptTime+interval*60000:null;
                        const timePending=earliest!==null&&Date.now()<earliest&&
                            !j.capacity_released_at;
                        const clockEligibility=earliest!==null&&!j.capacity_released_at
                            ?' · next periodic evaluator time ≥ '+
                                new Date(earliest).toLocaleString()+
                                (timePending?' (minimum spacing pending)':' (time spacing met)')
                            :'';
                        const eligible=monitoring
                            ?(next===null
                                ?' · next after '+cadence+' newer checkpoint update(s)'
                                :beesEvaluation
                                    ?' · periodic evaluation every '+cadence+' saved checkpoint(s), about '+
                                        spacing.toLocaleString()+' environment steps'+
                                        (currentValid&&currentUpdate>=next
                                            ?' · nominal interval reached; check saved snapshots/evaluator'
                                            :' · nominal next step ≈ '+next.toLocaleString())
                                    :currentValid&&currentUpdate>=next
                                        ?' · update eligibility reached; awaiting a saved checkpoint/evaluator receipt'
                                        :' · next checkpoint eligible at update ≥ '+
                                            next.toLocaleString())+clockEligibility
                            :'';
                        line.textContent=rule.suite_id+': last completed '+
                            receipt.successes+'/'+receipt.trials+
                            ' ('+(100*receipt.successes/receipt.trials).toFixed(1)+'%)'+
                            (Number.isSafeInteger(update)?' · '+progressUnit+' '+update.toLocaleString():'')+
                            eligible+
                            ' · checkpoint '+(receipt.checkpoint_sha256||'unreported')+
                            ' · suite SHA-256 '+(receipt.suite_sha256||'unreported')+
                            ' · runtime SHA-256 '+(receipt.runtime_sha256||'unverified')+
                            (receipt.evaluated_at?' · evaluated '+receipt.evaluated_at:'');
                    }
                    // Trainer counters alone never prove an evaluator
                    // missed a saved checkpoint. After a sustained interval,
                    // flag a possible monitoring stall for inspection rather
                    // than interpreting absent benchmark scores as poor play.
                    const spacing=rule.every_n_checkpoints||
                        j.evaluation_monitor?.every_n_checkpoints||1;
                    const lastUpdate=receipt?.steps_completed;
                    const updatesSince=Number.isSafeInteger(lastUpdate)
                        ?currentUpdate-lastUpdate:currentUpdate;
                    const intervalMinutes=rule.min_minutes_between_evaluations||
                        j.evaluation_monitor?.min_minutes_between_evaluations;
                    const lastTime=Date.parse(receipt?.evaluated_at||'');
                    const throttled=intervalMinutes&&Number.isFinite(lastTime)&&
                        Date.now()<lastTime+intervalMinutes*60000;
                    if(monitoring&&j.status==='running'&&
                        !j.capacity_released_at&&currentValid&&!throttled&&
                        (receipt||j.evaluation_monitor.include_baseline!==false)&&
                        updatesSince>=Math.max(20,3*spacing*checkpointInterval))
                        line.textContent+=' REVIEW: no newer accepted suite receipt across '+
                            updatesSince.toLocaleString()+
                            (beesEvaluation?' environment steps':' trainer updates')+
                            '. Check saved checkpoint availability, evaluator scheduler and archived failures. This is missing evaluation evidence, not a model score.';
                    if(mismatched.length)
                        line.textContent+=' WARNING: '+mismatched.length+
                            ' sampled archived receipt(s) use a different suite SHA-256 than the configured pin '+
                            pinned+'. Do not compare those outcomes.';
                    if(runtimes.size>1)
                        line.textContent+=' WARNING: sampled receipts use '+
                            runtimes.size+' evaluator runtime identities; compare only within one runtime.';
                    details.append(line);
                    if(typeof receipt?.suite_definition_canonical==='string') {
                        // The native receipt was fingerprint-checked before
                        // reaching this archive; these are actual frozen
                        // evaluation inputs, not guesses from the suite ID.
                        const definitionDetails=document.createElement('details');
                        persistDetailsOpen(definitionDetails,
                            'job-suite-definition:'+j.id+':'+rule.suite_id);
                        const summary=document.createElement('summary');
                        summary.textContent=rule.suite_id+
                            ' · inspect exact frozen suite definition';
                        const definition=document.createElement('pre');
                        try {
                            definition.textContent=JSON.stringify(
                                JSON.parse(receipt.suite_definition_canonical),null,2);
                        }catch {
                            definition.textContent=receipt.suite_definition_canonical;
                        }
                        definition.style.whiteSpace='pre-wrap';
                        definition.style.wordBreak='break-word';
                        definition.style.maxHeight='240px';
                        definition.style.overflow='auto';
                        definitionDetails.append(summary,definition);
                        details.append(definitionDetails);
                    }
                }
                if(j.live_execution?.evaluation_issue) {
                    const issue=document.createElement('p');
                    issue.textContent='Evaluator issue: '+j.live_execution.evaluation_issue;
                    details.append(issue);
                }
                learningCell.append(details);
            }
            const actions=cell(tr,'');
            if(['waiting_adapter','waiting_predecessor'].includes(j.status)&&!j.dispatch_id&&
                j.adapter==='unconfigured'&&isExperimentProject(j.project_id)&&!['bees','ants'].includes(j.project_id))
                actions.append(button('Edit',()=>editQueuedJob(j)));
            if(['tinybrains','courier'].includes(j.project_id)||
                j.project_id==='bees_native'&&!(j.frozen_parameters?.wan_actors>0))
                actions.append(button('Duplicate job',async()=>{
                    try {await duplicateJobIntoTrain(j,groupWorkers);}
                    catch(error){
                        // This control lives on Monitor, but its form and
                        // message are on Train. Never hide a duplication error.
                        selectTab('train');
                        feedback('hub-job-message',String(error.message||error));
                    }
                }));
            if(j.project_id==='bees_native'&&j.frozen_parameters?.wan_actors>0&&j.resource_bundle)
                actions.append(button('Duplicate original WAN group',()=>duplicateBeesWanGroup(j)));
            if(j.project_id==='bees_native'&&j.frozen_parameters?.wan_actors>0&&j.status==='running') {
                actions.append(button('Attach remote actor',async()=>{
                    try {
                        const occupied=(state.jobs||[]).filter(job=>job.project_id==='bees_rollout'&&
                            job.status!=='cancelled'&&!job.capacity_released_at);
                        const hosts=(state.machines||[]).filter(host=>host.id!==j.assigned_machine_id&&
                            host.status==='connected'&&!host.software_update_blocked&&
                            host.installed_projects?.includes('bees_rollout')&&
                            ['wan_release_sha256','trainer_sha256','runtime_version','wan_key_fingerprint']
                                .every(key=>host.design_catalog?.bees_rollout?.[key]===j.frozen_parameters[key])&&
                            !occupied.some(job=>job.assigned_machine_id===host.id));
                        if(!hosts.length)throw Error('No connected compatible unreserved Bees actor machine. Check Machines and activate its matching runtime.');
                        const id=prompt('Attach machine ID (eligible: '+hosts.map(host=>host.id).join(', ')+'):',hosts[0].id);
                        if(id===null)return;
                        const host=hosts.find(host=>host.id===id.trim());
                        if(!host)throw Error('Select one of the eligible machine IDs.');
                        const gpu=Boolean(host.verified_gpus?.length&&
                            (host.gpu_inventory_source!=='nvidia-smi-v1'||host.design_catalog?.bees_rollout?.cuda_enabled===true));
                        const defaults={cpus:host.reported_cpus,
                            ram_mb:Math.min(host.reported_ram_mb,Math.max(0,(host.reported_available_ram_mb||0)-2048)),
                            gpu_count:gpu?1:0};
                        const entered=prompt('Actor CPU/RAM (MiB)/GPU allocation as JSON:',JSON.stringify(defaults));
                        if(entered===null)return;
                        const resources=JSON.parse(entered);
                        const envs=prompt('Initial Unity players: ',String(Math.max(1,Math.min(4,resources.cpus,Math.floor((resources.ram_mb-2048)/2048)))));
                        if(envs===null)return;
                        const adaptive=confirm('Enable adaptive actor population? OK: adaptive, Cancel: fixed.');
                        const defaultProcesses=adaptive&&resources.gpu_count===0&&
                            resources.cpus>=16&&resources.ram_mb>=16384&&Number(envs)>=4
                            ?Math.min(8,Math.floor(resources.cpus/4),Math.floor(Number(envs)/2)):1;
                        const processes=prompt('Initial actor processes (1–8, no more than initial Unity players):',String(defaultProcesses));
                        if(processes===null)return;
                        if(!confirm('Attach and start '+host.id+' for '+(j.run_name||j.configuration_name)+
                            '? The running learner is unchanged.'))return;
                        await action('hub/distributed/bees/attach',{confirm_queue:true,learner_job_id:j.id,
                            actor:{machine_id:host.id,resources,envs:Number(envs),
                                auto_envs:adaptive,actor_processes:Number(processes),
                                device:resources.gpu_count===1?'cuda':'cpu'}});
                        feedback('hub-job-message','Remote actor assigned; it will start automatically.');
                        await reload();
                    }catch(error){feedback('hub-job-message',String(error.message||error));}
                }));
            }
            actions.append(button('Rename run',async()=>{
                const entered=prompt('Run name (optional; blank restores the configuration name):',
                    j.run_name||'');
                if(entered===null||entered.trim()===(j.run_name||''))return;
                try {
                    await action('hub/jobs/rename',{
                        job_id:j.id,run_name:entered.trim(),
                        expected_run_name:j.run_name||null,
                    });
                    feedback('hub-job-message','Run label updated. Trainer and job configuration are unchanged.');
                    await reload();
                }catch(error){feedback('hub-job-message',String(error.message||error));}
            }));
            if(j.status==='waiting_adapter'&&!j.lease_id)
                actions.append(button('Coordinate capacity',()=>allocateJob([j.id])));
            const automaticBeesGpuProbe=j.project_id==='bees_rollout'||j.project_id==='bees_native'&&
                machine?.design_catalog?.bees_native?.docker_gpu_start===true;
            if(automaticBeesGpuProbe&&j.status==='waiting_adapter'&&j.resources.gpu_count&&
                !probeHoldsClaim)
                actions.append(document.createTextNode('GPU access verified automatically at Start. '));
            if(!automaticBeesGpuProbe&&j.gpu_probe_block===null&&
                (!j.pending_bees_bundle_start||proof?.status==='rejected')&&
                (proof?.status!=='requested'||proof.automation_paused))
                actions.append(button(proof?.automation_paused?'Resume GPU access probe':
                    proof?.status==='verified'?'Recheck GPU device access':
                    proof?.status==='rejected'?'Retry GPU device access':'Check GPU device access',async()=>{
                    if(!confirm('Run an inert Linux GPU access probe for '+
                        j.configuration_name+' on '+machine.name+
                        '? It checks which render devices a short isolated probe can open. '+
                        'It does NOT train, reserve VRAM, authorize GPU execution, '+
                        'or guarantee isolation from other host processes.'))return;
                    try{
                        await action('hub/jobs/qualify-gpu',{
                            job_id:j.id,confirm_qualify:true,
                        });
                        feedback('hub-job-message',
                            'Inert GPU device probe requested. No training started.');
                        await reload();
                    }catch(e){feedback('hub-job-message',e.message);}
                }));
            if(!automaticBeesGpuProbe&&j.gpu_probe_block&&machine?.agent_platform==='linux'&&
                (proof?.status!=='requested'||proof.first_offered_at===null||proof.automation_paused))
                actions.append(document.createTextNode(j.gpu_probe_block+' '));
            if(j.gpu_probe_cleanup_ready)
                actions.append(button('Recheck GPU probe cleanup',async()=>{
                    if(!confirm('Ask the worker to verify GPU probe cleanup for '+j.configuration_name+'?'))return;
                    try {
                        await action('hub/jobs/qualify-gpu',{job_id:j.id,confirm_qualify:true,confirm_cleanup:true});
                        feedback('hub-job-message','GPU probe cleanup recheck requested.');
                        await reload();
                    }catch(error){feedback('hub-job-message',error.message);}
                }));
            if(j.status==='waiting_adapter'&&proof?.status==='requested'&&proof.first_offered_at===null)
                actions.append(button('Withdraw GPU probe',async()=>{
                    if(!confirm('Withdraw the undelivered GPU access probe for '+j.configuration_name+
                        '? The job keeps its current claim.'))return;
                    try{
                        await action('hub/jobs/withdraw-gpu-probe',{job_id:j.id,
                            expected_request_id:proof.request_id,confirm_withdraw:true});
                        feedback('hub-job-message','Undelivered GPU access probe withdrawn.');
                    }catch(error){
                        feedback('hub-job-message',error.message);
                    }
                    await reload();
                }));
            // The operator may start only the collectors, or preapprove one
            // bounded learner Start that waits for authenticated running
            // receipts. Neither control changes the group's fixed leases.
            if(j.status==='waiting_adapter'&&!unresolvedScheduledGroup&&
                j.distributed_rollout_managed===true&&groupWorkers.length>0&&
                groupWorkers.every(worker=>worker.status==='waiting_adapter'&&
                    !worker.dispatch_id&&worker.native_start_readiness?.eligible===true)) {
                const startDistributed=async (coordinated,recovery=false)=>{
                    const hosts=groupWorkers.map(worker=>worker.assigned_machine_id);
                    const gpus=groupWorkers.reduce((sum,worker)=>
                        sum+worker.resources.gpu_count,0);
                    const cpus=groupWorkers.reduce((sum,worker)=>
                        sum+worker.resources.cpus,0);
                    if(!confirm('Authorize '+groupWorkers.length+
                        ' pinned remote collectors across '+hosts.join(', ')+
                        ' with '+cpus+' leased CPUs'+
                        (gpus?' and '+gpus+' exclusive CUDA GPUs':'')+'? '+
                        'These are real native processes; CUDA access on Windows is cooperative. '+
                        'If any host, lease or native Start proof is invalid, no collector is authorized. '+
                        (coordinated
                            ?'Also authorize ONE learner GPU Start after all collectors have fresh verified running receipts. '+
                                'This permission expires after 20 minutes. '+
                                (recovery
                                    ?'You separately approve coordinator restart recovery after all original remote dispatches are freshly verified and the learner passes its native admission and HMAC endpoint checks again. '
                                    :'Coordinator restart disarms learner Start. ')+
                                'Changed collector dispatches, lease owners, HMAC identities or unsafe machine states disarm launch. '+
                                'If any collector exits before learner Start, remaining sidecars receive native Stop/cleanup requests. '
                            :'The learner must be started separately after verification. ')+
                        'All resource allocations stay fixed.'))return;
                    try {
                        const result=await action('hub/distributed/tinybrains/start-collectors',{
                            learner_job_id:j.id,
                            expected_collector_job_ids:groupWorkers.map(worker=>worker.id),
                            confirm_start:true,
                            ...(coordinated?{
                                start_learner_when_ready:true,confirm_learner_start:true,
                                ...(recovery?{
                                    resume_after_restart:true,confirm_restart_rearm:true,
                                }:{}),
                            }:{}),
                        });
                        feedback('hub-job-message',result.starts_authorized+
                            ' remote collector Starts authorized atomically. '+
                            (coordinated
                                ?'Learner Start preapproved'+
                                    (recovery?' for bounded restart-reconciled recovery':' for this coordinator session')+
                                    '; awaiting verified remote native owners.'
                                :'Start the learner separately after the collectors are verified.'));
                        await reload();
                    }catch(error){
                        feedback('hub-job-message',error.message);
                        await reload();
                    }
                };
                actions.append(button('Start collectors only',()=>startDistributed(false)));
                actions.append(button('Start coordinated group',()=>startDistributed(true)));
                actions.append(button('Start recoverable coordinated group',()=>startDistributed(true,true)));
            }
            // An early approval may be granted immediately after the
            // atomic reservation, before the worker lease receipts or GPU
            // probe have finished. All future Starts use the existing
            // qualified distributed collector/learner admission path.
            if(j.distributed_rollout_managed===true&&
                j.status==='waiting_adapter'&&!j.dispatch_id&&
                !j.distributed_abort_requested_at&&groupWorkers.length>0&&
                !unresolvedScheduledGroup&&!distributedLaunch?.status?.includes('pending')&&
                j.lease_id&&j.assigned_machine_id&&
                groupWorkers.every(worker=>worker.status==='waiting_adapter'&&
                    !worker.dispatch_id&&worker.lease_id&&worker.assigned_machine_id)) {
                const schedule=async recovery=>{
                    if(!confirm('Approve the complete distributed TinyBrains group for one future native Start when ALL pinned collector and learner machine claims are ready? '+
                        'This authorizes remote collectors and one learner Start after their native ownership is verified. '+
                        'The approval expires after 20 minutes. '+
                        (recovery
                            ?'You separately permit the pending approval to survive a coordinator restart, after fresh machine, lease, HMAC and GPU proof. '
                            :'A coordinator restart disarms the approval. ')+
                        'No dispatched worker or learner is retried, and all resources remain fixed. '+
                        'Verified native terminal reports release capacity.'))return;
                    try {
                        const plan=await action('hub/distributed/tinybrains/schedule-start',{
                            learner_job_id:j.id,
                            expected_collector_job_ids:groupWorkers.map(worker=>worker.id),
                            confirm_schedule:true,confirm_learner_start:true,
                            ...(recovery?{resume_after_restart:true,
                                confirm_restart_rearm:true}:{}),
                        });
                        feedback('hub-job-message',
                            'Distributed group '+plan.status+
                            '. The Hub will authorize all original remote collectors atomically when their leases and GPU admission are ready.');
                    }catch(error){feedback('hub-job-message',error.message);}
                    await reload();
                };
                actions.append(button('Schedule full group when ready',()=>schedule(false)));
                actions.append(button('Schedule recoverable group',()=>schedule(true)));
            }
            if(unresolvedScheduledGroup)
                actions.append(button('Cancel scheduled group',async()=>{
                    if(!confirm('Revoke future collector and learner Starts for this group? The queued native jobs and their resource claims stay unchanged.'))return;
                    try {
                        await action('hub/distributed/'+(courierGroup?'courier':'tinybrains')+'/cancel-start-plan',{
                            plan_id:scheduledGroup.id,confirm_cancel:true,
                        });
                        feedback('hub-job-message',
                            'Scheduled distributed group Start revoked; no native process was created by cancellation.');
                    }catch(error){feedback('hub-job-message',error.message);}
                    await reload();
                }));
            if(distributedLaunch?.status==='pending')
                actions.append(button('Cancel future learner Start',async()=>{
                    if(!confirm('Disarm this pending coordinated learner Start? '+
                        'The existing remote collector processes and all resource claims remain unchanged.'))return;
                    try{
                        await action('hub/distributed/'+(courierGroup?'courier':'tinybrains')+'/cancel-launch',{
                            learner_job_id:j.id,confirm_cancel:true,
                        });
                        feedback('hub-job-message',
                            'Future learner Start disarmed. Native collectors and reservations remain unchanged.');
                    }catch(error){feedback('hub-job-message',error.message);}
                    await reload();
                }));
            if(j.distributed_rollout_managed===true&&
                j.status==='waiting_adapter'&&!j.dispatch_id&&
                !j.distributed_abort_requested_at&&groupWorkers.length>0)
                actions.append(button('Abort distributed startup',async()=>{
                    if(!confirm('Abandon this unstarted TinyBrains learner and its '+
                        groupWorkers.length+' remote collectors? Undelivered Starts will be cancelled; '+
                        'already dispatched collectors receive native Stop requests. '+
                        'No running or uncertain process claim will be released without verified termination. '+
                        'The learner GPU claim is released only after every sidecar is proven stopped '+
                        'or absent. Native stops can remain pending on offline machines. '+
                        'Existing checkpoints and runs are never deleted.'))return;
                    try{
                        const result=await action('hub/distributed/tinybrains/abort-startup',{
                            learner_job_id:j.id,
                            expected_collector_job_ids:groupWorkers.map(worker=>worker.id),
                            confirm_abort:true,
                        });
                        feedback('hub-job-message',result.learner_cancelled
                            ?'Distributed startup cancelled; all native collector claims safely released.'
                            :'Distributed startup abort requested; awaiting sidecar Stop/absence receipts.');
                    }catch(error){feedback('hub-job-message',error.message);}
                    await reload();
                }));
            if(courierGroup&&j.status==='waiting_adapter'&&!j.dispatch_id&&
                !unresolvedScheduledGroup&&!j.distributed_abort_requested_at&&
                groupWorkers.length>0&&
                groupWorkers.every(worker=>worker.status==='waiting_adapter'&&
                    !worker.dispatch_id&&worker.lease_id&&worker.assigned_machine_id))
                {
                    const scheduleCourier=async recovery=>{
                        if(!confirm('Approve these original Courier PPO machine leases for one future group Start? '+
                            'When every worker has a fresh lease and GPU proof, the Hub will authorize '+
                            'all remote services in one transaction, then Start the learner only after '+
                            'authenticated running receipts. Approval expires after 20 minutes. '+
                            (recovery
                                ?'The pending approval may survive coordinator restart after fresh native owner, lease, HMAC and GPU proof. '
                                :'Coordinator restart disarms the approval. ')+
                            'No uncertain native process or incomplete PPO update will be retried.'))return;
                        try {
                            const plan=await action('hub/distributed/courier/schedule-start',{
                                learner_job_id:j.id,
                                expected_lineage_job_ids:groupWorkers.map(worker=>worker.id),
                                confirm_schedule:true,confirm_learner_start:true,
                                ...(recovery?{
                                    resume_after_restart:true,confirm_restart_rearm:true,
                                }:{}),
                            });
                            feedback('hub-job-message','Courier distributed group '+plan.status+
                                '; no native process Starts until original resource proof is complete.');
                        }catch(error){feedback('hub-job-message',error.message);}
                        await reload();
                    };
                    actions.append(button('Schedule Courier group when ready',()=>scheduleCourier(false)));
                    actions.append(button('Schedule recoverable Courier group',()=>scheduleCourier(true)));
                }
            if(courierGroup&&j.status==='waiting_adapter'&&!j.dispatch_id&&
                !unresolvedScheduledGroup&&!j.distributed_abort_requested_at&&groupWorkers.length>0&&
                groupWorkers.every(worker=>worker.status==='waiting_adapter'&&
                    !worker.dispatch_id&&worker.native_start_readiness?.eligible===true)) {
                {
                    const startCourier=async recovery=>{
                        if(!confirm('Authorize '+groupWorkers.length+
                            ' separately leased Courier PPO services and one subsequent learner Start? '+
                            'The learner Starts only after every original worker has a verified running native receipt. '+
                            'The approval expires after 20 minutes. '+
                            (recovery
                                ?'Coordinator restart retains the pending learner approval after fresh native running, lease and HMAC proof. '
                                :'Coordinator restart disarms the future learner Start. ')+
                            'No failed PPO owner or uncertain in-flight update is retried automatically.'))return;
                        try {
                            const result=await action('hub/distributed/courier/start-lineages',{
                                learner_job_id:j.id,
                                expected_lineage_job_ids:groupWorkers.map(worker=>worker.id),
                                confirm_start:true,confirm_learner_start:true,
                                ...(recovery?{
                                    resume_after_restart:true,confirm_restart_rearm:true,
                                }:{}),
                            });
                            feedback('hub-job-message',result.starts_authorized+
                                ' remote Courier Starts approved. Waiting for verified native owners.');
                        }catch(error){feedback('hub-job-message',error.message);}
                        await reload();
                    };
                    actions.append(button('Start Courier distributed group',()=>startCourier(false)));
                    actions.append(button('Start recoverable Courier group',()=>startCourier(true)));
                }
            }
            if(courierGroup&&j.status==='waiting_adapter'&&!j.dispatch_id&&
                !j.distributed_abort_requested_at&&groupWorkers.length>0)
                actions.append(button('Abort Courier distributed startup',async()=>{
                    if(!confirm('Abandon this unstarted Courier learner and its '+
                        groupWorkers.length+' remote PPO lineages? Running or uncertain native owners '+
                        'receive supervised Stop orders; all fixed CPU/GPU leases remain held '+
                        'until verified termination or absence. Checkpoints are preserved.'))return;
                    try {
                        const result=await action('hub/distributed/courier/abort-startup',{
                            learner_job_id:j.id,
                            expected_lineage_job_ids:groupWorkers.map(worker=>worker.id),
                            confirm_abort:true,
                        });
                        feedback('hub-job-message',result.learner_cancelled
                            ?'Courier distributed startup cancelled.'
                            :'Courier remote Stop reconciliation requested; claims remain reserved until verified.');
                    }catch(error){feedback('hub-job-message',error.message);}
                    await reload();
                }));
            const wanBundleMember=Boolean(j.resource_bundle)&&
                (j.project_id==='bees_rollout'||j.project_id==='bees_native'&&j.frozen_parameters?.wan_actors>0);
            if(j.status==='waiting_adapter'&&wanBundleMember)
                actions.append(Object.assign(document.createElement('span'),{
                    className:'hub-secondary',textContent:j.pending_bees_bundle_start?'Assigned; starts automatically.':'Start the previously reserved Bees group above.'}));
            if(j.status==='waiting_adapter'&&!j.pending_install_start&&!j.pending_bees_bundle_start&&!wanBundleMember&&
                (readiness?.eligible===true||
                    ['courier','tinybrains'].includes(j.project_id)&&
                    machine?.status==='connected'&&machine.local_executor_enabled===true&&
                    !machine.installed_projects?.includes(j.project_id)&&
                    j.resources?.gpu_count===0&&
                    !j.frozen_parameters?.remote_rollouts&&
                    !j.frozen_parameters?.remote_lineages)&&
                j.project_id!=='courier_lineage')
                actions.append(button('Start native job',async()=>{
                    const windows=machine.agent_platform==='win32';
                    const gpu=j.resources.gpu_count>0;
                    const autoRelease=$('hub-native-release-on-terminal').checked;
                    if(!confirm((gpu?'Authorize native '+(j.resources.gpu_mode==='shared'
                            ?'cooperative shared':'exclusive')+' GPU execution for ':
                        'Authorize native CPU/RAM-limited execution of ')+
                        j.configuration_name+' on '+machine.name+
                        '? Only locally installed adapter code selects the executable. '+
                        (gpu?(windows
                            ?'Windows CUDA selects the pinned UUID cooperatively; other programs are not isolated. '+
                                (j.resources.gpu_mode==='shared'
                                    ?'TinyBrains limits PyTorch allocator memory to '+j.resources.gpu_vram_mb+
                                        ' MiB; its '+j.resources.gpu_compute_pct+
                                        '% GPU compute budget is advisory, not enforced. '
                                    :'No GPU share or VRAM cap is enforced. ')
                            :'The Linux service verifies device access and ROCm visibility before training. '+
                                (j.resources.gpu_mode==='shared'
                                    ?'TinyBrains limits PyTorch allocator memory to '+j.resources.gpu_vram_mb+
                                        ' MiB; its '+j.resources.gpu_compute_pct+
                                        '% GPU compute budget is advisory. No hard GPU VRAM isolation is provided. '
                                    :'')):'')+
                        (windows?'Windows Stop requests checkpoint-preserving shutdown when the local adapter supports it; otherwise it force-terminates the Job Object process tree. ':
                            'Linux uses the locally selected service stop policy. ')+
                        (autoRelease?'The Hub will release this claim after verified finish or Stop. ':'')+
                        'This starts a real process; verify host capacity and experimental validity.'))return;
                    try{
                        await action('hub/jobs/start',{
                            job_id:j.id,confirm_start:true,release_on_terminal:autoRelease,
                        });
                        $('hub-native-release-on-terminal').checked=false;
                        feedback('hub-job-message',
                            'Start approved. If this simulation is not yet installed, the Hub will install and qualify it before launching.');
                        await reload();
                    }catch(e){feedback('hub-job-message',e.message);}
                }));
            if(j.status==='waiting_adapter'&&j.pending_install_start)
                actions.append(button('Cancel pending install/Start',async()=>{
                    if(!confirm('Withdraw the pending Start authorization for '+
                        j.configuration_name+'? The machine claim and any software installation remain.'))return;
                    try {
                        await action('hub/jobs/cancel-install-start',{
                            job_id:j.id,confirm_cancel:true,
                        });
                        feedback('hub-job-message','Pending Start approval withdrawn.');
                        await reload();
                    }catch(error){feedback('hub-job-message',error.message);}
                }));
            if(j.status==='start_requested'&&j.start_first_offered_at===null)
                actions.append(button(j.project_id==='bees_rollout'?'Cancel remote actor':'Withdraw Start',async()=>{
                    if(!confirm(j.project_id==='bees_rollout'?'Cancel this undelivered actor and release its machine?':
                        'Withdraw the undelivered Start for '+j.configuration_name+
                        '? The job returns to the queue and keeps its claim.'))return;
                    try{
                        await action('hub/jobs/withdraw-start',{job_id:j.id,
                            expected_dispatch_id:j.dispatch_id,confirm_withdraw:true});
                        feedback('hub-job-message',j.project_id==='bees_rollout'?'Actor cancelled; machine capacity released.':
                            'Start withdrawn. The job is queued with its existing claim.');
                    }catch(error){
                        feedback('hub-job-message',error.message);
                    }
                    await reload();
                }));
            else if(['start_requested','launch_requested','running','unverified']
                .includes(j.status)||j.project_id==='bees_rollout'&&j.status==='waiting_adapter'&&j.pending_bees_bundle_start)
                actions.append(button(j.project_id==='bees_rollout'?'Stop remote actor':'Stop managed job',async()=>{
                    const windows=machine?.agent_platform==='win32';
                    if(!confirm('Request native stop for '+j.configuration_name+
                        '? '+(windows
                            ?'Windows will request checkpoint-preserving shutdown when supported by the local adapter; otherwise it will force-terminate the owned Job Object process tree. '
                            :'Linux will use the locally installed systemd stop policy. ')+
                        'An offline agent may leave the stop request pending.'))return;
                    try{
                        await action('hub/jobs/stop',{
                            job_id:j.id,confirm_stop:true,
                        });
                        feedback('hub-job-message',j.status==='waiting_adapter'&&j.project_id==='bees_rollout'?
                            'Actor cancelled; machine capacity released.':'Stop recorded. Awaiting machine-local service confirmation.');
                        await reload();
                    }catch(e){feedback('hub-job-message',e.message);}
                }));
            if(j.project_id==='bees_native'&&j.status==='failed'&&j.capacity_released_at&&
                j.prelaunch_absence_verified!==true&&j.checkpoint_recovery_verified!==true) {
                if(j.checkpoint_reinspection_requested_at) {
                    actions.append(document.createTextNode('Checkpoint recovery pending'));
                }else {
                    actions.append(button('Recover checkpoint',async()=>{
                        if(!confirm('Verify the failed run’s saved optimizer and model on its original worker? Training will not restart and the failed status will be preserved.'))return;
                        try{
                            await action('hub/jobs/reinspect-checkpoint',{
                                job_id:j.id,confirm_reinspect:true,
                            });
                            feedback('hub-job-message','Checkpoint recovery requested from the original worker.');
                            await reload();
                        }catch(e){feedback('hub-job-message',e.message);}
                    }));
                }
            }
            if(j.project_id==='tinybrains'&&j.status==='finished'&&
                j.checkpoint_proof_required===true&&j.checkpoint_ready_verified!==true) {
                if(j.checkpoint_reinspection_requested_at) {
                    actions.append(document.createTextNode('Checkpoint recheck pending'));
                }else {
                    actions.append(button('Recheck finished checkpoint',async()=>{
                        if(!confirm('Ask the original authenticated Halifax agent to inspect '+
                            'the existing finished TinyBrains container and verify its '+
                            'resumable checkpoint? This does not restart training or '+
                            'modify the checkpoint. Restore frozen lineage bytes first.'))return;
                        try{
                            await action('hub/jobs/reinspect-checkpoint',{
                                job_id:j.id,confirm_reinspect:true,
                            });
                            feedback('hub-job-message',
                                'Checkpoint reinspection requested from the original worker.');
                            await reload();
                        }catch(e){feedback('hub-job-message',e.message);}
                    }));
                }
            }
            if(['finished','failed','stopped'].includes(j.status)&&linked)
                actions.append(button('Release completed capacity',async()=>{
                    if(!confirm('Release the native job’s Hub capacity after its terminal service report? The job history is preserved. This does not stop a process.'))return;
                    try{
                        await action('hub/leases/release',{
                            lease_id:j.lease_id,confirm_release:true,
                        });
                        feedback('hub-job-message','Completed job capacity released; history preserved.');
                        await reload();
                    }catch(e){feedback('hub-job-message',e.message);}
                }));
            if(j.status==='waiting_adapter'&&j.lease_id&&!j.dispatch_id&&
                !j.continuation_machine_id&&!j.resource_bundle&&
                !probeHoldsClaim) {
                actions.append(button('Move claim',async()=>{
                    const destination=selectedMoveDestination(j);
                    if(!destination)return;
                    if(!confirm('Move the queued claim for '+j.configuration_name+' to '+
                        destination.name+'? The new worker must acknowledge the claim. '+
                        'An armed scheduler can then start an eligible CPU job.'))return;
                    try {
                        const moved=await action('hub/jobs/move-claim',{job_id:j.id,
                            expected_lease_id:j.lease_id,machine_id:destination.id,
                            confirm_move:true});
                        feedback('hub-job-allocate-message','Claim moved to '+moved.machine_id+
                            ' and awaits a fresh worker receipt.');
                    }catch(error){
                        feedback('hub-job-allocate-message',error.message);
                    }
                    await reload();
                }));
                actions.append(button('Stage move',()=>{
                    const destination=selectedMoveDestination(j);
                    if(!destination)return;
                    stagedMoves.set(j.id,{job_id:j.id,expected_lease_id:j.lease_id,
                        machine_id:destination.id,label:j.project_id+' / '+j.configuration_name+
                            ' · '+j.assigned_machine_id+' → '+destination.id});
                    renderStagedMoves();
                }));
            }
            if(j.status==='waiting_adapter'&&j.lease_id&&!j.dispatch_id&&!probeHoldsClaim)
                actions.append(button('Release claim',async()=>{
                    if(!confirm('Release this advisory budget claim? No process is stopped.'))return;
                    try{
                        await action('hub/leases/release',{
                            lease_id:j.lease_id,confirm_release:true,
                        });
                        feedback('hub-job-allocate-message','Claim released; job remains queued.');
                        await reload();
                    }catch(e){feedback('hub-job-allocate-message',e.message);}
                }));
            if(['waiting_adapter','waiting_predecessor'].includes(j.status)&&
                !j.dispatch_id&&!hasSuccessor&&!probeHoldsClaim)actions.append(button('Cancel',async()=>{
                if(!confirm('Cancel this unstarted '+j.project_id+' job? No process is running.'))return;
                try{
                    await action('hub/jobs/cancel',{job_id:j.id,confirm_cancel:true});
                    feedback('hub-job-message','Cancelled job before execution.');
                    await reload();
                }catch(e){feedback('hub-job-message',e.message);}
            }));
            if(j.trial_batch&&!displayedTrialBatches.has(j.trial_batch.id)) {
                displayedTrialBatches.add(j.trial_batch.id);
                const queued=state.jobs.filter(job=>job.trial_batch?.id===j.trial_batch.id&&
                    job.status==='waiting_adapter'&&!job.dispatch_id);
                if(queued.length)actions.append(button('Cancel queued batch trials',async()=>{
                    if(!confirm('Cancel '+queued.length+' queued trials from batch '+j.trial_batch.id.slice(-8)+
                        ' across all projects? Trials already dispatched keep running.'))return;
                    try {
                        const result=await action('hub/trials/cancel-queued',{
                            trial_batch_id:j.trial_batch.id,
                            expected_job_ids:queued.map(job=>job.id),confirm_cancel:true,
                        });
                        feedback('hub-job-message','Cancelled '+result.cancelled_count+' queued trials.');
                        await reload();
                    }catch(error){feedback('hub-job-message',error.message);}
                }));
            }
            const groupForDeletion=state.jobs.filter(worker=>
                ['tinybrains_rollout','courier_lineage'].includes(worker.project_id)&&
                worker.frozen_parameters?.learner_job_id===j.id);
            if(j.adapter==='unconfigured'&&
                !roleParents.has(j.project_id)&&
                [j,...groupForDeletion].every(item=>
                    ['cancelled','finished','failed','stopped'].includes(item.status)&&
                    (!item.dispatch_id||Boolean(item.capacity_released_at)))) {
                const remove=button(groupForDeletion.length
                    ?'Delete completed group':'Delete old job',async()=>{
                    const groupIds=[j.id,...groupForDeletion.map(worker=>worker.id)];
                    if(!confirm('Permanently remove '+groupIds.length+' completed Hub job '+
                        (groupIds.length===1?'record':'records')+
                        ' and released claim history? Training artifacts, evaluator '+
                        'archives and downloaded exports are NOT deleted. Active or '+
                        'referenced jobs will be refused by the server.'))return;
                    try {
                        const result=await action('hub/jobs/delete',{
                            job_id:j.id,expected_job_ids:groupIds,
                            confirm_delete:true,
                        });
                        feedback('hub-job-message',
                            'Deleted '+result.deleted_count+' completed Hub job records. '+
                            'Native artifacts and evaluation archives were preserved.');
                        await reload();
                    }catch(error){feedback('hub-job-message',error.message);}
                });
                remove.className='danger';
                actions.append(remove);
            }
            // Most actions are intentionally behind one expandable control.
            // Starts, Stops and capacity actions remain immediately visible.
            const buttons=[...actions.querySelectorAll(':scope > button')];
            const primaryTitles=/^(Start native job|Stop managed job|Stop remote actor|Attach remote actor|Start coordinated group|Start recoverable coordinated group|Schedule full group when ready|Schedule recoverable group|Start Courier distributed group|Start recoverable Courier group|Schedule Courier group when ready|Schedule recoverable Courier group|Coordinate capacity|Release completed capacity)$/;
            const important=buttons.filter(b=>primaryTitles.test(b.textContent)).slice(0,2);
            const edit=buttons.find(b=>b.textContent==='Edit');
            if(edit)important.unshift(edit);
            const primary=document.createElement('div');
            primary.className='hub-job-action-primary';
            for(const item of important)primary.append(item);
            const logExport=controlsForRunLogExport(j);
            primary.append(logExport.control,logExport.fullEpisodesLabel);
            const more=document.createElement('div');
            more.className='hub-job-action-other';
            more.append(...[...actions.childNodes]);
            actions.replaceChildren();
            if(primary.childNodes.length)actions.append(primary);
            actions.append(logExport.message);
            if(j.status==='waiting_adapter'&&!j.lease_id) {
                const reason=capacityAllocationMessages.get(j.id);
                const message=document.createElement('p');
                message.id='hub-capacity-result-'+j.id;
                message.setAttribute('role','status');
                message.textContent=reason||'';
                message.hidden=!reason;
                actions.append(message);
            }else capacityAllocationMessages.delete(j.id);
            if(more.childNodes.length) {
                const menu=document.createElement('details');
                menu.className='hub-job-action-menu';
                persistDetailsOpen(menu,'job-actions:'+j.id);
                const heading=document.createElement('summary');
                const count=more.querySelectorAll('button').length;
                heading.textContent='More actions'+(count?' ('+count+')':'');
                menu.append(heading,more);
                actions.append(menu);
            }
            const columnNames=['Configuration','Revision','Status','Resources',
                'Learning progress','Actions'];
            [...tr.children].forEach((td,index)=>td.dataset.label=columnNames[index]);
            $('hub-job-rows').append(tr);
        }
        if(!records.length) {
            const tr=document.createElement('tr');
            cell(tr,'No queued jobs for this project.').colSpan=6;
            $('hub-job-rows').append(tr);
        }
        const waiting=records.filter(j=>j.status==='waiting_adapter').length;
        const blocked=records.filter(j=>j.status==='waiting_predecessor').length;
        const cancelled=records.filter(j=>j.status==='cancelled').length;
        const allocated=records.filter(j=>j.status==='waiting_adapter'&&j.lease_id).length;
        const running=records.filter(j=>j.status==='running').length;
        const pendingNative=records.filter(j=>[
            'start_requested','launch_requested','stop_requested'
        ].includes(j.status)).length;
        const uncertain=records.filter(j=>j.status==='unverified').length;
        feedback('hub-other-monitor',
            waiting+' ready to coordinate · '+blocked+' prequeued stages waiting on predecessors · '+
            allocated+' with advisory claims · '+
            running+' native services reported running · '+pendingNative+
            ' start/stop operations pending · '+uncertain+' requiring inspection · '+
            cancelled+' cancelled. Remote status is heartbeat-based.');
        $('hub-monitor-rows').replaceChildren();
        for(const j of hubVisibleJobs(records,30)) {
            const tr=document.createElement('tr');
            const live=j.live_execution;
            const progress=live?.progress||j.final_progress;
            cell(tr,projectJobLabel(j)+
                trialBatchLabel(j)+
                (j.continuation_of_job_id?' · continuation':''));
            cell(tr,(j.status==='waiting_predecessor'
                    ?j.predecessor_wait?.reason||'Waiting for predecessor'
                    :nativeJobLabel(j,j.status))+
                (j.capacity_released_at?' · capacity released':'')+
                (['finished','stopped','failed','unverified'].includes(j.status)&&
                    j.execution_diagnostic?' · '+j.execution_diagnostic:''));
            const learningCell=cell(tr,[hubBeesCurriculumSummary(j,progress?.steps_completed),learningSummary(j)].filter(Boolean).join(' · '));
            appendBeesOpponentControls(learningCell,j);
            cell(tr,progress?.source_modified_at
                ?new Date(progress.source_modified_at).toLocaleString():'—');
            const final=j.final_resource_usage;
            const peakJobMemory=final?.peak_job_memory_bytes??live?.peak_job_memory_bytes;
            const nativePeak=peakJobMemory==null?null:
                (peakJobMemory/1048576).toFixed(2)+' MiB peak Job Object memory';
            const measured=final?[
                nativePeak,
                final.peak_observed_memory_mb==null?null:
                    final.peak_observed_memory_mb.toLocaleString()+' MiB highest sampled RAM',
                final.cpu_time_seconds_high_water!=null
                    ?final.cpu_time_seconds_high_water.toFixed(2)+' highest reported CPU seconds'
                    :final.cpu_time_ns_high_water==null?null:
                        (final.cpu_time_ns_high_water/1e9).toFixed(2)+' highest reported CPU seconds',
            ].filter(Boolean).join(' · '):live?[
                nativePeak,
                live.memory_current_mb==null?null:
                    live.memory_current_mb.toLocaleString()+' MiB RAM',
                live.cpu_time_seconds!=null
                    ?Math.round(live.cpu_time_seconds).toLocaleString()+' CPU seconds'
                    :live.cpu_time_ns==null?null:
                        Math.round(live.cpu_time_ns/1e9).toLocaleString()+' CPU seconds',
                Number.isFinite(live.cpu_cores_used)
                    ?live.cpu_cores_used.toFixed(2)+' average CPU cores':null,
            ].filter(Boolean).join(' · '):'';
            const resourceCell=cell(tr,measured||'—');
            if(final)resourceCell.title='Retained samples from '+final.first_observed_at+
                ' to '+final.last_observed_at+'. Earlier samples may have been lost on coordinator restart.';
            $('hub-monitor-rows').append(tr);
        }
        if(!records.length) {
            const tr=document.createElement('tr');
            cell(tr,'No project jobs yet.').colSpan=5;
            $('hub-monitor-rows').append(tr);
        }
        const physical=$('hub-gpu-bind-machine');
        const previousGpuMachine=physical.value;
        const candidates=state.machines.filter(m=>
            m.status==='connected'&&
            (m.agent_platform==='linux'&&m.gpu_inventory_source==='amdgpu-sysfs-v1'||
             m.agent_platform==='win32'&&m.gpu_inventory_source==='nvidia-smi-v1'));
        refreshSelectOptions(physical, [new Option('Select machine with physical GPUs',''),
            ...candidates.map(m=>new Option(m.name+' ('+m.id+')',m.id))]);
        if(candidates.some(m=>m.id===previousGpuMachine))
            physical.value=previousGpuMachine;
        else if(candidates.length===1)physical.value=candidates[0].id;
        if(lastGpuBindingMachine!==physical.value) {
            const selected=candidates.find(m=>m.id===physical.value);
            const inventory=selected?.gpus?.length
                ?selected.gpus.map(g=>({
                    id:g.id,vram_mb:g.vram_mb,
                    pci_address:g.pci_address||'',
                }))
                :(selected?.observed_gpus||[]).map((g,index)=>({
                    id:'gpu'+index,vram_mb:g.vram_mb,
                    pci_address:g.pci_address,
                }));
            $('hub-gpu-bind-json').value=JSON.stringify(inventory,null,2);
            lastGpuBindingMachine=physical.value;
        }
        const budgetMachine=$('hub-budget-machine');
        const selectedBudgetId=budgetMachine.value;
        refreshSelectOptions(budgetMachine, [new Option('Select machine',''),
            ...state.machines.map(m=>new Option(m.name+' ('+m.id+')',m.id))]);
        const preferred=state.machines.some(m=>m.id===selectedBudgetId)
            ?selectedBudgetId:state.machines[0]?.id||'';
        budgetMachine.value=preferred;
        const budgetSelected=state.machines.find(m=>m.id===preferred);
        if(!budgetDraft||budgetDraft.machine_id!==preferred) {
            budgetDraft=budgetSelected?{
                machine_id:preferred,cpus:budgetSelected.cpus,
                ram_mb:budgetSelected.ram_mb,
            }:null;
            $('hub-budget-cpus').value=budgetSelected?.cpus??'';
            $('hub-budget-ram').value=budgetSelected?.ram_mb??'';
        }
        $('hub-budget-save').disabled=!budgetSelected;
        const gpuBudgetMachine=$('hub-gpu-budget-machine');
        const priorGpuBudgetId=gpuBudgetMachine.value;
        const budgetCandidates=state.machines.filter(m=>(m.gpus||[]).length>0);
        refreshSelectOptions(gpuBudgetMachine, [new Option('Select GPU machine',''),
            ...budgetCandidates.map(m=>new Option(m.name+' ('+m.id+')',m.id))]);
        const chosenGpuBudget=budgetCandidates.some(m=>m.id===priorGpuBudgetId)
            ?priorGpuBudgetId:budgetCandidates[0]?.id||'';
        gpuBudgetMachine.value=chosenGpuBudget;
        const selectedGpuBudget=budgetCandidates.find(m=>m.id===chosenGpuBudget);
        if(!gpuBudgetDraft||gpuBudgetDraft.machine_id!==chosenGpuBudget) {
            gpuBudgetDraft=selectedGpuBudget?{
                machine_id:chosenGpuBudget,gpus:structuredClone(selectedGpuBudget.gpus),
            }:null;
            $('hub-gpu-budget-json').value=JSON.stringify(
                (selectedGpuBudget?.gpus||[]).map(g=>({
                    id:g.id,vram_mb:g.vram_mb,
                    ...(g.pci_address?{pci_address:g.pci_address}:{}),
                    hub_vram_mb:g.hub_vram_mb??g.vram_mb,
                    hub_compute_pct:g.hub_compute_pct??100,
                })),null,2);
        }
        $('hub-gpu-budget-save').disabled=!selectedGpuBudget;
        $('hub-machine-rows').replaceChildren();
        for(const m of state.machines) {
            const tr=document.createElement('tr');
            // These are Hub ledger reservations, not observed CPU/RAM usage.
            const claims=state.reservations.filter(l=>l.machine_id===m.id&&
                ['active','offered','acknowledged'].includes(l.status));
            const claimedCpus=claims.reduce((sum,l)=>sum+(l.resources?.cpus||0),0);
            const claimedRam=claims.reduce((sum,l)=>sum+(l.resources?.ram_mb||0),0);
            // These are measurements from reporting Hub-owned native jobs
            // only. Bees workers, OS services and other software are excluded.
            const activeJobs=state.jobs.filter(j=>j.assigned_machine_id===m.id&&
                ['running','stop_requested'].includes(j.status));
            const sampledCpu=activeJobs.filter(j=>
                Number.isFinite(j.live_execution?.cpu_cores_used));
            const sampledRam=activeJobs.filter(j=>
                Number.isFinite(j.live_execution?.memory_current_mb));
            const observedCpu=sampledCpu.reduce((sum,j)=>
                sum+j.live_execution.cpu_cores_used,0);
            const observedRam=sampledRam.reduce((sum,j)=>
                sum+j.live_execution.memory_current_mb,0);
            const overClaimed=m.capacity_overcommitted===true;
            const machineName=cell(tr,'');
            machineName.append(recordHeading(m.name),
                Object.assign(document.createElement('span'),{
                    className:'hub-secondary',textContent:m.id}));
            const reports=state.machine_software?.[m.id]||{};
            const active=state.machine_active_software?.[m.id]||{};
            const releases=state.software_release_catalog;
            const status=cell(tr,'');
            status.append(recordHeading(m.status==='connected'?'Connected':m.status),
                ...(overClaimed?[Object.assign(document.createElement('span'),{
                    className:'hub-secondary',textContent:'Claims exceed reported capacity'})]:[]));
            const names=[...new Set([...Object.keys(active),...Object.keys(reports),
                ...(state.machine_software_requests?.[m.id]||[]),...(m.bootstrap_projects||[])])];
            const hubVersion=$('hub-version-status')?.dataset;
            const readiness=hubBeesReadiness(m,state,{level:hubVersion?.updateLevel,reason:hubVersion?.updateReason});
            if(readiness) {
                const line=document.createElement('div');
                line.append(hubReadinessMark(readiness.level,readiness.level==='green'?'Bees ready':
                    readiness.level==='yellow'?'Bees update pending':'Bees not ready'),
                    document.createTextNode(' · '+readiness.reason));
                status.append(line);
            }
            for(const name of names) {
                const report=reports[name];
                const installed=active[name]||(report?.status==='active'?report:null);
                const latest=name==='bees'?releases?.bees_platforms?.[m.agent_platform]:releases?.components?.[name];
                const problem=releases?.errors?.[name];
                const matches=installed&&latest&&installed.version===latest.version&&
                    installed.sha256===latest.sha256;
                const short=entry=>entry?.version?.slice(0,8)||'unknown';
                const line=document.createElement('div');
                const heading=document.createElement('strong');
                heading.textContent=name+': ';
                let summary;
                if(!latest)summary='Latest release unavailable';
                else if(!installed)summary='Active version unverified';
                else if(matches)summary='Up to date';
                else if(latest.activation_ready===false)
                    summary='Published update awaiting safe Hub source activation';
                else summary='Update available';
                if(m.status!=='connected')summary='Last reported: '+summary;
                if(problem)summary+=' · Release check issue';
                line.append(heading,summary);
                const versions=document.createElement('div');
                versions.textContent='Active '+short(installed)+' · Latest '+short(latest);
                line.append(versions);
                if(report&&report.status!=='active') {
                    const pending=document.createElement('div');
                    pending.textContent='Update '+report.status+' ('+short(report)+')'+
                        (report.message?' · '+report.message:'');
                    line.append(pending);
                }
                line.title=[
                    'Active release: '+(installed?.version||'not reported'),
                    'Latest published release: '+(latest?.version||'not available'),
                    ...(latest?.source_commit?['Latest source commit: '+latest.source_commit]:[]),
                    ...(report?.message?[report.message]:[]),
                    ...(problem?[problem]:[]),
                ].join('\n');
                status.append(line);
            }
            if(!names.length&&m.agent_enrolled) {
                const line=document.createElement('div');
                line.textContent='No worker software version reported';
                status.append(line);
            }
            const lastConnection=(state.machine_connection_events||[])
                .filter(event=>event.machine_id===m.id).slice(-1)[0];
            if(lastConnection)status.title=
                'Last connectivity event: '+lastConnection.event+' at '+lastConnection.at+
                '; ongoing native jobs are not stopped merely by disconnection.';
            if(overClaimed)
                status.title='Hub claims exceed fresh agent CPU/RAM capacity; new starts require renewed receipts. Existing processes are not stopped.';
            const cpuCell=cell(tr,m.cpus+' configured'+
                (m.reported_cpus!=null?' / '+m.reported_cpus+' reported':'')+
                ' / '+claimedCpus+' claimed'+
                (m.status==='connected'&&m.host_cpu_busy_pct!=null
                    ?' · '+m.host_cpu_busy_pct.toFixed(1)+'% host busy (all processes)':'')+
                (sampledCpu.length?' · '+observedCpu.toFixed(2)+
                    ' average cores from '+sampledCpu.length+'/'+activeJobs.length+
                    ' Hub native jobs':''));
            cpuCell.title='Host busy percentage includes Bees, external training and the OS; Hub native job samples are a subset and must not be added to it.';
            const cpuSummary=recordHeading(m.cpus+' configured / '+
                (m.reported_cpus??'unreported')+' reported');
            const cpuDetail=document.createElement('span');
            cpuDetail.className='hub-secondary';
            cpuDetail.textContent=claimedCpus+' reserved'+
                (m.status==='connected'&&m.host_cpu_busy_pct!=null
                    ?' · '+m.host_cpu_busy_pct.toFixed(1)+'% host busy':'')+
                (sampledCpu.length?' · '+observedCpu.toFixed(2)+
                    ' cores used by sampled Hub jobs':'');
            cpuCell.replaceChildren(cpuSummary,cpuDetail);
            const ramCell=cell(tr,'');
            ramCell.append(recordHeading(m.ram_mb.toLocaleString()+
                ' MiB configured / '+(m.reported_ram_mb?.toLocaleString()??'unreported')+
                ' MiB reported'));
            const ramDetail=document.createElement('span');
            ramDetail.className='hub-secondary';
            ramDetail.textContent=claimedRam.toLocaleString()+' MiB reserved'+
                (m.status==='connected'&&m.reported_available_ram_mb!=null
                    ?' · '+m.reported_available_ram_mb.toLocaleString()+' MiB host available':
                    m.status==='connected'&&m.reported_free_ram_mb!=null
                        ?' · '+m.reported_free_ram_mb.toLocaleString()+' MiB host free':'')+
                (sampledRam.length?' · '+Math.round(observedRam).toLocaleString()+
                    ' MiB from sampled Hub jobs':'');
            ramCell.append(ramDetail);
            const verified=new Map((m.verified_gpus||[]).map(g=>[g.id,g]));
            const configured=(m.gpus||[]).map(g=>{
                const matched=verified.get(g.id);
                return g.id+' ('+g.vram_mb+' MiB configured; Hub budget '+
                    (g.hub_vram_mb??g.vram_mb)+' MiB / '+
                    (g.hub_compute_pct??100)+'% compute) · '+
                    (matched?'PCI '+matched.pci_address+' verified, '+
                        matched.vram_mb+' MiB verified device capacity'
                        :g.pci_address?'PCI '+g.pci_address+' not observed':
                            'No PCI binding');
            });
            const discovered=(m.observed_gpus||[]).map(g=>
                g.pci_address+' ('+g.vram_mb+' MiB'+
                (g.used_vram_mb==null?'':', '+g.used_vram_mb+' MiB used')+
                (g.gpu_busy_pct==null?'':', '+g.gpu_busy_pct+'% host busy')+
                (g.power_w==null?'':', '+g.power_w+' W host GPU')+
                (g.temperature_c==null?'':', '+g.temperature_c+'°C GPU')+
                (g.hotspot_temperature_c==null?'':', '+g.hotspot_temperature_c+
                    '°C hotspot')+')');
            const gpuCell=cell(tr,'');
            if(!configured.length)gpuCell.append(recordHeading('No configured GPUs'));
            else for(const description of configured) {
                const line=document.createElement('div');
                line.className='hub-secondary';
                line.textContent=description;
                gpuCell.append(line);
            }
            if(discovered.length)
                gpuCell.append(recordDetail('machine-gpu:'+m.id,
                    'Detected host GPU telemetry ('+discovered.length+')',
                    discovered.join(' · ')));
            const capability=m.execution_capabilities;
            const recoveryOnly=m.local_executor_enabled&&!m.installed_projects?.length;
            const control=cell(tr,m.status==='connected'
                ?recoveryOnly?'Native recovery only · no installed adapters'
                :m.local_executor_enabled
                    ?m.native_preflight_passed
                        ?(m.agent_platform==='win32'
                            ?'Windows Job Object CPU/RAM preflight passed · GPU not isolated'
                            :'Linux kernel cgroup CPU/RAM preflight passed · GPU not isolated')
                        :'Native start blocked · preflight incomplete or failed'
                    :'Observation only'+(capability?.cgroup_v2_detected
                        ?' · Linux cgroup v2 detected':'')
                :'Offline or not verified');
            control.title=recoveryOnly
                ?'The native journal can inspect and stop owned jobs.'
                :m.native_preflight_passed
                ?'Authenticated local native preflight passed; verify limits for each launched job. GPU not isolated.'
                :m.native_preflight_reason||
                    capability?.reason||'No authenticated native capability report.';
            const unity=m.design_catalog?.bees_native||m.design_catalog?.bees_rollout;
            if(m.design_catalog?.bees_native&&![2,3].includes(m.design_catalog.bees_native.native_job_protocol)) {
                const warning=document.createElement('div');
                warning.className='hub-secondary';
                warning.textContent='Native runner outdated: rebuild and activate a current Unity release before queuing training.';
                control.append(warning);
            }
            if(unity?.activation_status) {
                const status=document.createElement('div');
                status.className='hub-secondary';
                status.textContent='Unity '+unity.loaded_build_id+' · '+
                    (unity.activation_status==='active'?'active':
                        unity.activation_status==='pending'?'new build awaiting old Bees claims and idle activation':
                        'activation failed: '+(unity.activation_issue||'inspect agent'));
                if(unity.selected_release_sha256)
                    status.title='Selected release '+unity.selected_release_sha256;
                control.append(status);
            }
            cell(tr,m.last_seen_at?.replace('T',' ').slice(0,19)||'—');
            const actions=cell(tr,'');
            actions.append(button(m.agent_enrolled?'Rotate':'Enroll',async()=>{
                const rotate=m.agent_enrolled;
                if(!confirm((rotate?'Rotate':'Enroll')+' machine credential for '+m.id+
                    '? Rotation invalidates the old credential.'))return;
                try{
                    const result=await action('hub/machines/enroll',{
                        machine_id:m.id,confirm_enroll:true,confirm_rotate:rotate,
                    });
                    $('hub-enrollment-token').value=result.agent_token;
                    feedback('hub-enrollment-message',
                        'Credential issued for '+m.id+'. Copy it now; it cannot be retrieved later.');
                    await reload();
                }catch(e){feedback('hub-enrollment-message',e.message);}
            }));
            // Only an offline identity can be approved for replacement.
            // A signed-in same-owner Tailscale node must then claim this
            // identity within 15 minutes; this button issues no secret.
            if(m.agent_enrolled&&m.status==='offline')
                actions.append(button('Allow reinstall',async()=>{
                    if(!confirm('Permit a one-time new Tailscale enrollment for '+
                        m.id+' within 15 minutes? It will replace the old machine credential. '+
                        'Existing job history is preserved. The Hub refuses if native jobs or capacity claims remain.'))return;
                    try{
                        const result=await action('hub/machines/approve-reinstall',{
                            machine_id:m.id,confirm_reinstall:true,
                        });
                        feedback('hub-enrollment-message',
                            'Reinstall approved for '+m.id+' until '+
                            new Date(result.expires_at).toLocaleTimeString()+
                            '. Run the worker installer again on that machine.');
                        await reload();
                    }catch(e){feedback('hub-enrollment-message',e.message);}
                }));
            if(m.agent_enrolled)actions.append(button('Revoke',async()=>{
                if(!confirm('Disable machine agent access for '+m.id+'?'))return;
                try{
                    await action('hub/machines/revoke',{machine_id:m.id,confirm_revoke:true});
                    $('hub-enrollment-token').value='';
                    feedback('hub-enrollment-message','Revoked machine credential for '+m.id);
                    await reload();
                }catch(e){feedback('hub-enrollment-message',e.message);}
            }));
            if(m.status==='connected'&&m.local_executor_enabled) {
                // Software installation is an independent, authenticated
                // machine action; no job is launched by this button.
                const requested=new Set(state.machine_software_requests?.[m.id]||[]);
                for(const project of ['tinybrains','courier','bees']) {
                    if(project==='bees'&&m.installed_projects?.includes('bees_native'))continue;
                    const installed=(m.installed_projects||[]).includes(
                        {tinybrains:'tinybrains_rollout',courier:'courier_lineage',bees:'bees_rollout'}[project]);
                    const already=requested.has(project);
                    if(!installed&&!already)
                        actions.append(button('Install '+({tinybrains:'TinyBrains',courier:'Courier',bees:'Bees Unity'}[project]),async()=>{
                            try{
                                await action('hub/machines/install',{
                                    machine_id:m.id,projects:[project],confirm_install:true,
                                });
                                feedback('hub-enrollment-message',
                                    project+' installation requested for '+m.id+
                                    '. The worker updater will install it without stopping existing jobs.');
                                await reload();
                            }catch(error){feedback('hub-enrollment-message',error.message);}
                        }));
                }
            }
            if(m.agent_enrolled) {
                const overriding=state.machine_update_policies?.[m.id]==='override';
                actions.append(button(overriding?'Wait for jobs':'Override update',async()=>{
                    const mode=overriding?'defer':'override';
                    if(mode==='override'&&!confirm(
                        'Authorize mid-job software activation on '+m.id+
                        '? The worker will only activate components whose native ownership can be preserved; incompatible live jobs must still wait.'))return;
                    try {
                        await action('hub/machines/update',{
                            machine_id:m.id,mode,
                            ...(mode==='override'?{confirm_override:true}:{})
                        });
                        await reload();
                    }catch(error){feedback('hub-enrollment-message',error.message);}
                }));
            }
            const machineButtons=[...actions.querySelectorAll(':scope > button')];
            const machineActions=document.createElement('div');
            machineActions.className='hub-machine-actions';
            machineActions.append(...machineButtons);
            actions.append(machineActions);
            [...tr.children].forEach((td,index)=>td.dataset.label=[
                'Machine','Agent and software','CPU capacity','RAM capacity',
                'GPUs','Native controls','Last seen','Machine actions'][index]);
            $('hub-machine-rows').append(tr);
        }
        if(!state.machines.length) {
            const tr=document.createElement('tr');
            cell(tr,'No registered machines.').colSpan=8;
            $('hub-machine-rows').append(tr);
        }
        const readiness=$('hub-machine-readiness');
        if(readiness) {
            readiness.replaceChildren();
            for(const machine of state.machines) {
                const installed=new Set(machine.installed_projects||[]);
                const capabilities=[];
                if(machine.status!=='connected')
                    capabilities.push('Agent offline');
                else if(!machine.local_executor_enabled)
                    capabilities.push('Observation only — approve a trusted native adapter on this host');
                else if(!machine.native_preflight_passed)
                    capabilities.push('Native preflight incomplete');
                if(installed.has('tinybrains'))
                    capabilities.push('TinyBrains learner'+
                        (machine.tinybrains_remote_rollout_count>0
                            ?' · '+machine.tinybrains_remote_rollout_count+
                                ' approved remote collector endpoint(s)'
                            :' · local only; no remote collectors pinned'));
                if(installed.has('tinybrains_rollout'))
                    capabilities.push('TinyBrains collector'+
                        (machine.tinybrains_rollout_slots?.length
                            ?' · '+machine.tinybrains_rollout_slots.length+
                                ' private listener slots: '+
                                machine.tinybrains_rollout_slots.map(s=>s.endpoint).join(', ')
                            :machine.tinybrains_rollout_endpoint
                                ?' · '+machine.tinybrains_rollout_endpoint
                                :' · no approved endpoint'));
                if(installed.has('courier'))
                    capabilities.push('Courier learner'+
                        (machine.courier_remote_lineage_endpoints?.length
                            ?' · '+machine.courier_remote_lineage_endpoints.length+
                                ' remote endpoints pinned'+
                                (machine.courier_remote_ppo_settings
                                    ?' · remote PPO settings supported'
                                    :' · remote PPO settings not supported')
                            :' · local only; no remote lineage endpoints pinned'));
                if(installed.has('courier_lineage'))
                    capabilities.push('Courier collector installed'+
                        (machine.courier_lineage_remote_ppo_settings
                            ?' · remote PPO settings supported'
                            :' · remote PPO settings not supported'));
                const suites=machine.evaluation_suites||{};
                for(const project of ['tinybrains','courier']) {
                    const count=suites[project]?.length||0;
                    if(count)capabilities.push(project+' evaluator suites: '+count);
                }
                if(!capabilities.length)capabilities.push('No approved training adapters');
                const row=document.createElement('p');
                const name=document.createElement('strong');
                name.textContent=machine.name+' ('+machine.id+'): ';
                row.append(name,document.createTextNode(capabilities.join(' · ')));
                readiness.append(row);
            }
            if(!state.machines.length)readiness.textContent='No enrolled machines.';
            const source=state.software_release_catalog?.sources?.tinybrains;
            const line=document.createElement('p');
            const label=document.createElement('strong');
            label.textContent='TinyBrains automatic source updates: ';
            const short=sha=>sha?sha.slice(0,12):'not available';
            line.append(label,document.createTextNode(source
                ?source.branch+' · latest '+short(source.latest_commit)+
                    ' · checkout '+short(source.checkout_commit)+
                    ' · activated '+short(source.activated_commit)+
                    (state.software_release_catalog?.errors?.tinybrains
                        ?' · publisher error: '+
                            state.software_release_catalog.errors.tinybrains:'')
                :'Not configured: no approved Halifax TinyBrains checkout was discovered.'));
            readiness.append(line);
        }
        const selectedProject=$('hub-lease-project').value;
        const leaseProjects=projectOptions();
        refreshSelectOptions($('hub-lease-project'), leaseProjects.map(p=>
            new Option(projectName(p.id),p.id)));
        $('hub-lease-project').value=leaseProjects.some(p=>p.id===selectedProject)
            ?selectedProject:project;
        const selectedMachine=$('hub-lease-machine').value;
        const machines=state.machines.filter(m=>m.status==='connected');
        refreshSelectOptions($('hub-lease-machine'), [...machines.map(m=>
            new Option(m.name+' ('+m.id+')',m.id))]);
        if(machines.some(m=>m.id===selectedMachine))
            $('hub-lease-machine').value=selectedMachine;
        $('hub-lease-request').disabled=!machines.length;
        $('hub-lease-rows').replaceChildren();
        const leases=state.reservations.filter(l=>
            l.issued_by==='experiment-hub' && l.status!=='released');
        for(const lease of leases.slice().reverse()) {
            const tr=document.createElement('tr');
            cell(tr,lease.project_id);
            cell(tr,lease.machine_id);
            cell(tr,lease.resources.cpus+' / '+lease.resources.ram_mb+' MiB');
            cell(tr,(lease.resources.gpus||[]).join(', ')||'None');
            cell(tr,lease.status==='offered'?'Awaiting agent receipt'
                :lease.receipt_fresh?'Agent receipt fresh'
                :'Acknowledged previously; receipt not fresh');
            const actions=cell(tr,'');
            const owner=(state.jobs||[]).find(j=>j.id===lease.job_id);
            if(owner&&!['waiting_adapter','finished','failed','stopped']
                .includes(owner.status)) {
                actions.textContent='Stop or verify managed job before release';
            }else actions.append(button('Release',async()=>{
                if(!confirm('Release the coordination lease for '+lease.project_id+
                    ' on '+lease.machine_id+
                    '? This only frees Hub scheduling capacity; it does not stop any process.'))return;
                try{
                    await action('hub/leases/release',{
                        lease_id:lease.id,confirm_release:true,
                    });
                    feedback('hub-lease-message',
                        'Lease released. Existing processes were not affected.');
                    await reload();
                }catch(e){feedback('hub-lease-message',e.message);}
            }));
            $('hub-lease-rows').append(tr);
        }
        if(!leases.length){
            const tr=document.createElement('tr');
            cell(tr,'No outstanding coordination leases.').colSpan=6;
            $('hub-lease-rows').append(tr);
        }
    }
    let stateRequests=0,stateRequestSequence=0,stateAppliedSequence=0;
    async function reload() {
        stateRequests++;
        const sequence=++stateRequestSequence;
        try {
            const options={cache:'no-store',signal:AbortSignal.timeout(60000)};
            const [r,catalog]=await Promise.all([
                fetch('/api/hub/state',options),
                fetch('/api/hub/software/releases',options)
                    .then(response=>response.ok?response.json():null)
                    .catch(()=>null),
            ]);
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'Hub state unavailable');
            if(sequence<stateAppliedSequence)return;
            stateAppliedSequence=sequence;
            data.software_release_catalog=catalog;
            const apply=()=>{
                state=data;
                const initial=!initialDesignLoaded;
                if(initial) {
                    initialDesignLoaded=true;
                    const projects=projectOptions();
                    const fallback=primaryProject(document.documentElement.dataset.hubDefaultProject||'bees');
                    if(!projects.some(item=>item.id===project))
                        project=projects.some(item=>item.id===fallback)?fallback:
                            projects[0]?.id||fallback;
                }
                // The initial HTML contains an empty JSON placeholder. Populate
                // it from the connected trusted adapter, including its digest,
                // rather than saving an unintentionally empty native job.
                let seeded=false;
                if(!editing&&$('hub-config-json').value.trim()==='{}') {
                    const defaults=projectDefaultParameters();
                    if(Object.keys(defaults).length) {
                        $('hub-config-json').value=JSON.stringify(defaults,null,2);
                        seeded=true;
                    }
                }
                display();
                if(seeded)syncTinyBrainsEditor(JSON.parse($('hub-config-json').value));
                if(initial&&restoreDesign&&!editing&&!designSaving) {
                    const saved=state.configurations.find(c=>c.active!==false&&c.id===restoreDesign.id&&
                        c.project_id===project&&restoreDesign.project===project);
                    restoreDesign=null;
                    if(saved)editSavedConfiguration(saved);
                    else {
                        // The previous creation might not have committed.
                        // Do not resurrect stale browser form values as a
                        // new copy of a formerly selected configuration.
                        resetEditor();
                    }
                }
                selectTab(tab);
            };
            if(tab==='compare')withCompareViewport(apply);
            else apply();
        }catch(e){
            if(sequence>=stateAppliedSequence)feedback('hub-config-message',e.message);
        }finally{stateRequests--;}
    }
    function populateBeesForm(p) {
        if(!p || typeof p!=='object' || !p.trainer)throw Error('Not a Bees training definition.');
        if(typeof closeQueuedEditor==='function')closeQueuedEditor();
        $('name').value=p.name||'';
        $('group').value=p.group||'';
        $('steps').value=p.max_steps||20000000;
        $('scenario-seed').value=p.scenario_seed??'';
        $('unlimited-steps').checked=p.unlimited_steps===true;
        $('minutes').value=p.max_minutes??'';
        $('stall').value=p.stall_minutes??'';
        $('args').value=(p.env_args||[]).join('\n');
        $('stage-name').value=p.stage_name||'Initial combat';
        $('stage-target').value=p.target_timeout_pct??'';
        $('stage-rows').replaceChildren();
        for(const st of p.stages||[])addCurriculumStage(st);
        if(typeof updateStageLabels==='function')updateStageLabels();
        $('evaluation-mode').value=p.evaluation_mode||'none';
        $('benchmark-target-enabled').checked=Boolean(p.benchmark_target);
        $('benchmark-target-wins').value=p.benchmark_target?.min_win_rate_pct??70;
        $('benchmark-target-timeouts').value=p.benchmark_target?.max_timeout_rate_pct??5;
        $('benchmark-target-matches').value=p.benchmark_target?.min_matches??100;
        $('benchmark-target-passes').value=p.benchmark_target?.consecutive_passes??2;
        $('reserve-heldout').checked=p.reserve_heldout===true;
        for(const option of $('bees-training-metrics').options)
            option.selected=(p.metric_selection||[]).includes(option.value);
        $('replicate-enabled').checked=Number(p.replicates||1)>1;
        $('replicate-count').value=p.replicates||3;
        for(const [key,val] of Object.entries(p.trainer.hyperparameters||{})) {
            if($('trainer-'+key))$('trainer-'+key).value=String(val);
        }
        $('trainer-num_layers').value=p.trainer.network_settings?.num_layers??3;
        $('trainer-normalize').value=String(p.trainer.network_settings?.normalize??false);
        $('trainer-seed').value=p.trainer.seed??0;
        feedback('message','Draft loaded. Review the training form before queuing.');
    }

    for(const b of document.querySelectorAll('[data-hub-go]'))
        b.addEventListener('click',()=>selectTab(b.dataset.hubGo));
    addComparisonSlot();
    addComparisonSlot();
    if(typeof ResizeObserver==='function') {
        const plotResize=new ResizeObserver(entries=>{
            const width=Math.round(entries[0].contentRect.width);
            if(width>0&&width!==lastComparisonChartWidth&&
                lastComparisonChart&&tab==='compare')
                drawComparisonCharts(lastComparisonChart.runs,
                    lastComparisonChart.keys,lastComparisonChart.xKey);
        });
        plotResize.observe($('hub-compare-plots'));
    }
    $('hub-compare-add-run').addEventListener('click',()=>{
        addComparisonSlot();
        saveComparisonRuns();
        renderComparison();
        loadComparison();
    });
    $('hub-historical-import-submit').addEventListener('click',async()=>{
        const input=$('hub-historical-audit-file'),file=input.files?.[0];
        const note='hub-historical-import-status';
        if(!file) {
            feedback(note,'Choose a completed independent checkpoint audit JSON file.');
            return;
        }
        if(project!=='tinybrains') {
            feedback(note,'Historical checkpoint import is available only for TinyBrains.');
            return;
        }
        try {
            if(file.size<1||file.size>65536)
                throw Error('Historical audit must be a nonempty JSON file of at most 64 KiB.');
            const report=JSON.parse(await file.text());
            if(!report||report.project_id!=='tinybrains'||report.complete!==true||
                !Array.isArray(report.results)||!report.results.length||
                report.results.length>128)
                throw Error('Select a complete TinyBrains independent checkpoint audit.');
            const result=await action('hub/evaluation/historical',report);
            feedback(note,(result.imported?'Imported':'Previously imported')+
                ' historical checkpoint audit: '+result.record_count+
                ' frozen-suite observations. Source remains read-only.');
            input.value='';
            await reload();
        }catch(error) {
            feedback(note,'Historical audit import refused: '+
                String(error.message||error));
        }
    });
    $('hub-compare-metric').addEventListener('change',()=>{
        comparisonMetricOverrides.set(project,selectedComparisonMetrics());
        saveView();
        renderComparison();
    });
    $('hub-compare-x-axis').addEventListener('change',()=>{
        comparisonAxes.set(project,$('hub-compare-x-axis').value);
        saveView();
        renderComparison();
    });
    for(const format of ['csv','json'])
        $('hub-compare-export-'+format).addEventListener('click',()=>{
            try{exportComparison(format);}
            catch(error){
                feedback('hub-compare-export-message',String(error.message||error));
            }
        });
    const replayChoice=$('hub-compare-export-replays');
    replayChoice.addEventListener('change',()=>{
        feedback('hub-compare-replays-note',replayChoice.checked
            ?'Replay inclusion requested for the next complete diagnostic ZIP export. Click Export complete job diagnostics to create it; only available replay files can be included.'
            :'Raw replay files are excluded. This option only applies to Export complete job diagnostics.');
    });
    const exportAllMetricsLabel=document.createElement('label');
    const exportAllMetricsToggle=document.createElement('input');
    exportAllMetricsToggle.type='checkbox';
    exportAllMetricsToggle.id='hub-export-all-recorded-metrics';
    exportAllMetricsLabel.append(exportAllMetricsToggle,
        document.createTextNode(' Export every recorded metric, including those not retained in charts'));
    replayChoice.closest('label').before(exportAllMetricsLabel);
    const latestExportButton=document.createElement('button');
    latestExportButton.id='hub-compare-export-latest';
    latestExportButton.type='button';
    latestExportButton.textContent='Export latest run';
    latestExportButton.disabled=true;
    $('hub-compare-export-full').insertAdjacentElement('afterend',latestExportButton);
    for(const [id,latestOnly] of [
        ['hub-compare-export-full',false],['hub-compare-export-latest',true],
    ]) {
        $(id).addEventListener('click',async()=>{
            try{await exportCompleteComparison(latestOnly);}
            catch(error){
                feedback('hub-compare-export-message',String(error.message||error));
            }
        });
    }
    function candidateRankingText(decision) {
        if(!Array.isArray(decision.ranked)||!decision.ranked.length)
            throw Error('No comparable independently evaluated candidates.');
        return 'Equal-weight mean across identical frozen suites; differences are not proof of superiority.\n'+
            decision.ranked.map((candidate,i)=>
                (i+1)+'. '+candidate.job_id+' · '+
                (candidate.score*100).toFixed(2)+'% mean\n   '+
                candidate.suites.map(suite=>
                    suite.suite_id+': '+suite.successes+'/'+suite.trials+' ('+
                    (100*suite.successes/suite.trials).toFixed(2)+'%)').join(' | ')
            ).join('\n');
    }
    $('hub-compare-selection-preview').addEventListener('click',async()=>{
        try {
            const ids=compareSlots.map(slot=>$('hub-compare-'+slot).value).filter(Boolean);
            const decision=await action('hub/candidates/rank',{candidate_job_ids:ids});
            feedback('hub-compare-selection-ranking',candidateRankingText(decision));
        }catch(error) {
            feedback('hub-compare-selection-ranking',String(error.message||error));
        }
    });
    $('hub-compare-selection-queue').addEventListener('click',async()=>{
        try {
            if(!['courier','tinybrains','bees_native'].includes(project))
                throw Error('Model promotion needs a checkpoint-capable evaluated adapter.');
            const candidateIds=compareSlots.map(slot=>$('hub-compare-'+slot).value)
                .filter(Boolean);
            if(candidateIds.length<2||new Set(candidateIds).size!==candidateIds.length)
                throw Error('Choose at least two distinct candidate runs.');
            const configuration=(state.configurations||[])
                .find(c=>c.active!==false&&c.project_id===project&&
                    c.id===$('hub-compare-selection-config').value);
            if(!configuration)throw Error('Select a saved configuration for the next stage.');
            const resources=JSON.parse($('hub-compare-selection-resources').value);
            const payload={
                candidate_job_ids:candidateIds,
                configuration_id:configuration.id,
                expected_revision:configuration.revision,resources,
            };
            const jobs=candidateIds.map(id=>state.jobs.find(j=>j.id===id));
            const wan=project==='bees_native'&&jobs.some(j=>j?.frozen_parameters?.wan_actors>0);
            const wanNotice=wan
                ?'\nThe winner retains its original learner host and actor machines, CPU/RAM/GPU budgets and environment counts. All previous actor capacity must be released. The new group is reserved atomically; native Starts still require qualified group authorization.'
                :'';
            if(wan)payload.reuse_wan_group=true;
            const optimizerNotice=project==='bees_native'
                ?'\nThe selected winner retains its training seed and PPO hyperparameters (including its learning rate). The saved next-stage configuration supplies all other settings.'
                :'';
            if(project==='bees_native')payload.inherit_winner_optimizer=true;
            const complete=jobs.every(j=>j&&
                ['finished','stopped'].includes(j.status)&&j.capacity_released_at);
            if(complete) {
                const decision=await action('hub/candidates/rank',payload);
                const winner=decision.ranked[0];
                if(!confirm('Queue the best independently evaluated '+project+
                    ' candidate?\n'+candidateRankingText(decision)+
                    '\nThe next stage resumes only when the native model bytes still match the evaluated checkpoint.'+optimizerNotice+wanNotice))return;
                const result=await action('hub/candidates/promote',{
                    ...payload,expected_winner_job_id:winner.job_id,
                    confirm_queue:true,
                });
                feedback('hub-compare-selection-message',
                    'Queued exact-model continuation '+result.job.id+
                    ' from winning candidate '+winner.job_id+
                    (result.bundle_id?' · reserved WAN bundle '+result.bundle_id:'')+'.');
            }else {
                if(!confirm('Schedule '+candidateIds.length+' '+project+
                    ' candidates for automatic best-model selection when all complete? The coordinator will require identical suites, verified final model bytes and released capacity; invalid results require review.'+optimizerNotice+wanNotice))return;
                const plan=await action('hub/candidates/schedule',{
                    ...payload,confirm_queue:true,
                });
                feedback('hub-compare-selection-message',
                    'Scheduled selection '+plan.id+'. Automatic queueing requires an armed native scheduler.');
            }
            await reload();
        }catch(error){
            feedback('hub-compare-selection-message',String(error.message||error));
        }
    });
    $('hub-compare-selection-cancel-id').addEventListener('change',()=>{
        const id=$('hub-compare-selection-cancel-id').value;
        $('hub-compare-selection-review').disabled=!(state.candidate_selections||[])
            .some(p=>p.id===id&&p.status==='needs_review');
    });
    $('hub-compare-selection-review').addEventListener('click',async()=>{
        const id=$('hub-compare-selection-cancel-id').value;
        try {
            const plan=(state.candidate_selections||[]).find(p=>p.id===id);
            if(!plan||plan.status!=='needs_review')
                throw Error('Select a review-required candidate decision.');
            // A fresh ranking validates every frozen suite, model byte digest,
            // native completion and capacity release before operator consent.
            const decision=await action('hub/candidates/rank',{
                candidate_job_ids:plan.candidate_job_ids,
            });
            if(decision.project_id!==plan.project_id)
                throw Error('The candidate project changed; cancel this plan.');
            const winner=decision.ranked[0];
            if(!confirm('Resolve reviewed selection '+plan.id+' and queue the winning '+
                plan.project_id+' checkpoint?\n'+candidateRankingText(decision)+
                '\nThe original frozen next-stage configuration and resources will be used.'+
                (plan.inherit_winner_optimizer?' The winner retains its exact training seed and PPO hyperparameters.':'')+
                (plan.reuse_wan_group?' The winning original Bees WAN actor layout will be reserved again.':'')))return;
            const result=await action('hub/candidates/promote',{
                selection_plan_id:plan.id,
                candidate_job_ids:plan.candidate_job_ids,
                configuration_id:plan.configuration_id,
                expected_revision:plan.expected_revision,
                resources:plan.resources,
                ...(plan.reuse_wan_group?{reuse_wan_group:true}:{}),
                ...(plan.inherit_winner_optimizer?{inherit_winner_optimizer:true}:{}),
                expected_winner_job_id:winner.job_id,
                confirm_review:true,confirm_queue:true,
            });
            feedback('hub-compare-selection-message',
                'Reviewed selection '+plan.id+' queued pinned continuation '+result.job.id+'.');
            await reload();
        }catch(error){
            feedback('hub-compare-selection-message',String(error.message||error));
        }
    });
    $('hub-compare-selection-cancel').addEventListener('click',async()=>{
        const selectionId=$('hub-compare-selection-cancel-id').value;
        if(!selectionId)return;
        if(!confirm('Cancel pending candidate selection '+selectionId+
            '? Existing training jobs are unaffected.'))return;
        try {
            await action('hub/candidates/cancel',{
                selection_id:selectionId,confirm_cancel:true,
            });
            feedback('hub-compare-selection-message',
                'Candidate selection cancelled; existing jobs remain unchanged.');
            await reload();
        }catch(error){
            feedback('hub-compare-selection-message',String(error.message||error));
        }
    });
    $('hub-project').addEventListener('change',()=>{
        if(designSaving){$('hub-project').value=project;return;}
        project=$('hub-project').value;resetEditor();display();selectTab(tab);
    });
    // Evaluation definitions are authored separately, then referenced by a
    // saved Design revision. Never mutate the evaluation or queue a job here.
    document.addEventListener('hub-use-saved-evaluation',event=>{
        const selection=event.detail||{};
        if(project!=='tinybrains')return;
        const c=state?.configurations?.find(item=>
            item.active!==false&&item.project_id==='tinybrains'&&
            item.id===selection.configuration_id&&
            item.revision===selection.configuration_revision);
        if(!c) {
            feedback('hub-config-message',
                'The source Design revision has changed. Reopen or duplicate the evaluation against the latest saved Design.');
            selectTab('design');
            return;
        }
        if(!editSavedConfiguration(c))return;
        selectTab('design');
        // Avoid silently discarding an existing multi-suite or Stop policy.
        if(c.evaluation_monitor?.all_of||c.evaluation_stop) {
            feedback('hub-config-message',
                'This Design already has multi-suite or stopping rules. Review them before selecting the new evaluation; no monitoring policy was replaced.');
            return;
        }
        const games=Number(selection.games);
        if(!selection.suite_id||!Number.isSafeInteger(games)||games<1) {
            feedback('hub-config-message','Saved evaluation is missing its suite ID or game count.');
            return;
        }
        setEvaluationEditor({
            ...(c.evaluation_monitor||{}),
            suite_id:selection.suite_id,
            min_trials:games,
            every_n_checkpoints:c.evaluation_monitor?.every_n_checkpoints??10,
        },true,null);
        feedback('hub-config-message',
            'Evaluation selected for monitoring. Review the cadence and trial count, then click Save revision. The source environment and saved evaluation remain unchanged.');
    });
    $('hub-config-cancel').addEventListener('click',resetEditor);
    $('hub-copy-bees-form').addEventListener('click',()=>{
        if(project!=='bees')return;
        try {
            const payload=trainingFormPayload();
            if(!resetEditor())return;
            $('hub-config-name').value=payload.name||'Bees draft';
            $('hub-config-json').value=JSON.stringify(payload,null,2);
            renderDesignEditor();
            feedback('hub-config-message','Copied current Bees training form. Save draft to retain it.');
        }catch(e){feedback('hub-config-message',e.message);}
    });
    $('hub-config-form').addEventListener('submit',async e=>{
        e.preventDefault();
        if(designSaving)return;
        designSaving=true;
        const save=$('hub-config-save'),cancel=$('hub-config-cancel');
        save.disabled=true;cancel.disabled=true;
        try {
            const payload={
                project_id:project,
                name:$('hub-config-name').value,
                parameters:readDesignControls(),
                ...(project!=='bees'?evaluationFromEditor():{}),
            };
            if(!editing&&!draftId)draftId=newDesignIdentity();
            // Persist before POST so a response loss or manual reload cannot
            // accidentally detach a saved record from its editor.
            saveView();
            const saved=await action('hub/configurations',{
                ...payload,...(editing||{draft_id:draftId}),
            });
            editing={id:saved.id,revision:saved.revision};
            draftId=null;restoreDesign=null;
            save.textContent='Save revision';
            saveView();
            feedback('hub-config-message','Saved revision '+saved.revision+'. No training scheduled.');
            await reload();
        }catch(err){
            feedback('hub-config-message',err.message);
        }finally{
            designSaving=false;save.disabled=false;cancel.disabled=false;
        }
    });
    $('hub-save-bees-draft').addEventListener('click',async()=>{
        if (typeof editingId!=='undefined' && editingId) {
            feedback('message','Finish editing the queued experiment before saving a new draft.');
            return;
        }
        try {
            const params=trainingFormPayload();
            const title=params.name?.trim();
            if(!title)throw Error('Enter a training name before saving a draft.');
            const result=await action('hub/configurations',{
                project_id:'bees',name:title,parameters:params,
            });
            feedback('message','Saved '+result.name+' as an editable draft in Design. No job queued.');
            await reload();
        }catch(err){feedback('message',err.message);}
    });
    $('hub-enrollment-clear').addEventListener('click',()=>{
        $('hub-enrollment-token').value='';
        feedback('hub-enrollment-message','Token display cleared. Rotate it if the token was lost.');
    });
    $('hub-machine-form').addEventListener('submit',async e=>{
        e.preventDefault();
        try {
            await action('hub/machines',{
                id:$('hub-machine-id').value.trim(),
                name:$('hub-machine-name').value,
                cpus:Number($('hub-machine-cpus').value),
                ram_mb:Number($('hub-machine-ram').value),
                gpus:JSON.parse($('hub-machine-gpus').value),
            });
            feedback('hub-placements','Machine registered as unverified. An agent must establish resource ownership before execution.');
            await reload();
        }catch(err){feedback('hub-placements',err.message);}
    });
    $('hub-budget-machine').addEventListener('change',()=>{
        budgetDraft=null;
        display();
    });
    $('hub-budget-form').addEventListener('submit',async e=>{
        e.preventDefault();
        const machine=state?.machines.find(m=>
            m.id===$('hub-budget-machine').value);
        if(!machine||!budgetDraft||machine.id!==budgetDraft.machine_id) {
            feedback('hub-budget-message','Select a registered machine.');
            return;
        }
        const cpus=Number($('hub-budget-cpus').value);
        const ram=Number($('hub-budget-ram').value);
        if(!confirm('Set the Hub scheduling budget for '+machine.name+
            ' to '+cpus+' CPU slots and '+ram+' MiB RAM? '+
            'This does not measure or reserve capacity for existing Bees, Ants, or other workloads. '+
            'Disarm automation first; active native jobs are not stopped or resized.'))return;
        try{
            const result=await action('hub/machines/budget',{
                machine_id:machine.id,cpus,ram_mb:ram,
                expected_cpus:budgetDraft.cpus,
                expected_ram_mb:budgetDraft.ram_mb,
                confirm_budget:true,
            });
            budgetDraft={machine_id:machine.id,cpus:result.cpus,
                ram_mb:result.ram_mb};
            feedback('hub-budget-message',
                'Hub budget '+result.cpus+' CPUs / '+result.ram_mb+
                ' MiB · Existing claims '+result.claimed_cpus+' CPUs / '+
                result.claimed_ram_mb+' MiB. No processes changed.');
            await reload();
        }catch(error){feedback('hub-budget-message',error.message);}
    });
    $('hub-gpu-budget-machine').addEventListener('change',()=>{
        gpuBudgetDraft=null;
        display();
    });
    $('hub-gpu-budget-form').addEventListener('submit',async event=>{
        event.preventDefault();
        const machine=state?.machines.find(m=>
            m.id===$('hub-gpu-budget-machine').value);
        if(!machine||!gpuBudgetDraft||gpuBudgetDraft.machine_id!==machine.id) {
            feedback('hub-gpu-budget-message','Select a registered GPU machine.');
            return;
        }
        let requested;
        try{requested=JSON.parse($('hub-gpu-budget-json').value);}
        catch(error){feedback('hub-gpu-budget-message',error.message);return;}
        if(!confirm('Change Hub GPU scheduling budgets on '+machine.name+
            '? This leaves capacity for unmanaged training only in the Hub ledger; '+
            'it does not enforce GPU memory or compute quotas. Disarm automation '+
            'and release outstanding GPU-bearing leases first.'))return;
        try {
            const result=await action('hub/machines/gpu-budget',{
                machine_id:machine.id,expected_gpus:gpuBudgetDraft.gpus,
                gpus:requested,confirm_budget:true,
            });
            gpuBudgetDraft=null;
            lastGpuBindingMachine=null;
            feedback('hub-gpu-budget-message',
                result.changed?'GPU admission budgets saved. No existing processes changed.':
                    'GPU admission budgets unchanged.');
            await reload();
        }catch(error){
            feedback('hub-gpu-budget-message',error.message);
        }
    });
    $('hub-gpu-bind-machine').addEventListener('change',()=>{
        lastGpuBindingMachine=null;
        display();
    });
    $('hub-gpu-bind-form').addEventListener('submit',async e=>{
        e.preventDefault();
        const machineId=$('hub-gpu-bind-machine').value;
        const machine=state?.machines.find(m=>m.id===machineId);
        if(!machine){
            feedback('hub-gpu-bind-message',
                'Select a connected machine with a fresh AMDGPU or NVIDIA report.');
            return;
        }
        let desired;
        try{desired=JSON.parse($('hub-gpu-bind-json').value);}
        catch(error){feedback('hub-gpu-bind-message',error.message);return;}
        if(!confirm('Replace logical GPU bindings on '+machine.name+
            '? Each PCI address must match the connected agent. '+
            'Any outstanding GPU leases block this change. '+
            'This does not enable GPU execution or hardware isolation.'))return;
        try{
            await action('hub/machines/gpus',{
                machine_id:machineId,gpus:desired,confirm_bind:true,
            });
            feedback('hub-gpu-bind-message',
                'Physical GPU bindings saved. This is identity-aware advisory scheduling only.');
            await reload();
        }catch(error){feedback('hub-gpu-bind-message',error.message);}
    });
    const shareMode=$('hub-request-gpu-mode');
    shareMode.addEventListener('change',()=>{
        const shared=shareMode.value==='shared';
        $('hub-request-share-vram').disabled=!shared;
        $('hub-request-share-compute').disabled=!shared;
    });
    function selectedResourceRequest(){
        const mode=shareMode.value;
        return {
            cpus:Number($('hub-request-cpus').value),
            ram_mb:Number($('hub-request-ram').value),
            gpus:$('hub-request-gpus').value.split(',').map(s=>s.trim()).filter(Boolean),
            gpu_count:Number($('hub-request-gpu-count').value),
            min_gpu_vram_mb:Number($('hub-request-gpu-vram').value),
            gpu_mode:mode,
            gpu_vram_mb:mode==='shared'
                ?Number($('hub-request-share-vram').value):0,
            gpu_compute_pct:mode==='shared'
                ?Number($('hub-request-share-compute').value):100,
        };
    }
    $('hub-lease-request').addEventListener('click',async()=>{
        const projectId=$('hub-lease-project').value;
        const machineId=$('hub-lease-machine').value;
        if(!machineId){
            feedback('hub-lease-message','Connect an authenticated machine first.');
            return;
        }
        if(!confirm('Create a persistent, advisory coordination lease for '+
            projectId+' on '+machineId+
            '? The agent will acknowledge receipt, but no hardware isolation or training execution is provided.'))return;
        try{
            const created=await action('hub/leases',{
                project_id:projectId,machine_id:machineId,
                resources:selectedResourceRequest(),confirm_request:true,
            });
            feedback('hub-lease-message',
                'Coordination lease issued: '+created.id+'. Awaiting agent receipt.');
            await reload();
        }catch(e){feedback('hub-lease-message',e.message);}
    });
    $('hub-preview').addEventListener('click',async()=>{
        try {
            const query=new URLSearchParams({
                cpus:$('hub-request-cpus').value,
                ram_mb:$('hub-request-ram').value,
                gpus:$('hub-request-gpus').value.trim(),
                gpu_count:$('hub-request-gpu-count').value,
                min_gpu_vram_mb:$('hub-request-gpu-vram').value,
                gpu_mode:shareMode.value,
                gpu_vram_mb:shareMode.value==='shared'
                    ?$('hub-request-share-vram').value:'0',
                gpu_compute_pct:shareMode.value==='shared'
                    ?$('hub-request-share-compute').value:'100',
            });
            const r=await fetch('/api/hub/placements?'+query,{cache:'no-store'});
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'No placement result.');
            feedback('hub-placements',(data.placements||[]).map(p=>
                p.machine_name+': '+(p.capacity_fits?'Advisory capacity fits':'Unavailable')+
                (p.suggested_gpus?.length?' · GPUs '+p.suggested_gpus.join(', '):'')+
                placementObservedLoad(p)+
                (p.observed_headroom_block?' · Current Start blocked: '+p.observed_headroom_block:'')+
                ' — '+p.reason
            ).join('\n')||'No registered machines.');
        }catch(e){feedback('hub-placements',e.message);}
    });

    $('hub-automation-arm').addEventListener('click',async()=>{
        const ids=[...$('hub-automation-machines').querySelectorAll('input:checked')]
            .map(input=>input.value);
        if(!ids.length) {
            feedback('hub-automation-status','Select at least one native-capable machine.');
            return;
        }
        const adopt=$('hub-automation-adopt-running').checked;
        const resume=$('hub-automation-resume-after-restart').checked;
        const rebalance=$('hub-automation-rebalance').checked;
        const gpu=$('hub-automation-gpu').checked;
        const gpuClaim=$('hub-automation-gpu-claim').checked;
        const gpuProbe=$('hub-automation-gpu-probe').checked;
        if(gpuProbe&&!gpuClaim) {
            feedback('hub-automation-status','Enable GPU claims to automate Linux device-access probes.');
            return;
        }
        if(resume&&(gpu||gpuClaim||gpuProbe)) {
            feedback('hub-automation-status','Unattended restart restoration currently supports CPU-only automation.');
            return;
        }
        if(!confirm('Arm native queue automation on '+ids.join(', ')+
            '? This will start eligible CPU jobs and release verified completed capacity. You confirm that unmanaged host workloads have been accounted for. Restart disarms automation by default.'+
            (resume?' You explicitly authorize CPU-only scheduling recovery after coordinator or agent restart, after fresh native and lease proof. This does not enable machine boot startup. Uncertain jobs or changed credentials cancel the permission.':'')+
            (adopt?' Previously automated running or completed jobs will be re-adopted ONLY after fresh, same-dispatch native inspection and verified lease ownership. Uncertain jobs block arming; existing native processes will not be relaunched.':'')+
            (gpu?' This session may also start eligible Linux or Windows GPU jobs with separately verified sharing support.':'')+
            (gpuClaim?' This session may claim exclusive GPU or locally approved cooperative CUDA/ROCm shared capacity.':'')+
            (gpuProbe?' It may run inert Linux device-denial probes for qualified exclusive or shared GPU claims.':'')+
            (rebalance?' This session may move its own unstarted claims between armed hosts after a capacity drop.':'')))return;
        try {
            await action('hub/automation',{
                enabled:true,machine_ids:ids,rebalance_queued:rebalance,
                adopt_reconciled_running:adopt,confirm_adopt_running:adopt,
                resume_after_restart:resume,confirm_restart_rearm:resume,
                confirm_agent_restart_rearm:resume,
                start_qualified_gpu:gpu,claim_exclusive_gpu:gpuClaim,probe_exclusive_gpu:gpuProbe,
                confirm_arm:true,confirm_untracked_load:true,
            });
            await reload();
        }catch(error){feedback('hub-automation-status',error.message);}
    });
    $('hub-automation-disarm').addEventListener('click',async()=>{
        if(!confirm('Disarm future automatic allocations, Start directives, and any pending restart permission? Already delivered Starts may still be executing; existing processes are NOT stopped and capacity claims remain held. Use manual Stop and native inspection to resolve suspended Start requests.'))return;
        try {
            await action('hub/automation',{enabled:false,confirm_disarm:true});
            await reload();
        }catch(error){feedback('hub-automation-status',error.message);}
    });
    $('hub-apply-claim-moves').addEventListener('click',async()=>{
        const moves=[...stagedMoves.values()];
        if(applyingMoves||!moves.length)return;
        if(moves.some(move=>state?.jobs?.find(job=>job.id===move.job_id)
            ?.gpu_qualification?.holds_claim)) {
            feedback('hub-job-allocate-message',
                'A staged claim is held by a GPU probe. Wait for verified cleanup or remove that move.');
            return;
        }
        if(!confirm('Apply these '+moves.length+' queued claim moves together?\n'+
            moves.map(move=>move.label).join('\n')+
            '\nNew claims need fresh worker receipts. An armed scheduler can then start eligible CPU jobs.'))return;
        applyingMoves=true;
        renderStagedMoves();
        try {
            const result=await action('hub/jobs/move-claims',{
                moves:moves.map(({job_id,expected_lease_id,machine_id})=>
                    ({job_id,expected_lease_id,machine_id})),confirm_move:true,
            });
            for(const move of moves)
                if(stagedMoves.get(move.job_id)===move)stagedMoves.delete(move.job_id);
            feedback('hub-job-allocate-message','Moved '+result.moves.length+' claims together. Awaiting fresh worker receipts.');
        }catch(error){
            feedback('hub-job-allocate-message',error.message);
        }finally{
            applyingMoves=false;
            renderStagedMoves();
            await reload();
        }
    });
    $('hub-global-allocate').addEventListener('click',async()=>{
        const projects=new Set((state.jobs||[]).filter(j=>
            j.adapter==='unconfigured'&&j.status==='waiting_adapter'&&!j.lease_id)
            .map(j=>j.project_id));
        if(!projects.size){
            feedback('hub-global-allocate-result','No unclaimed pending jobs.');
            return;
        }
        if(!confirm('Coordinate remaining Hub capacity across '+projects.size+
            ' non-Bees project(s)? This makes durable bookkeeping claims only; no workloads launch and no OS resource isolation is provided.'))return;
        try{
            const result=await action('hub/jobs/allocate',{
                all_projects:true,confirm_allocate:true,
            });
            const allocated=result.results.filter(x=>x.status==='claimed').length;
            const blocked=allocationBlocks(result.results);
            feedback('hub-global-allocate-result',
                allocated+' new advisory claims across projects'+
                (blocked?' · '+blocked:'')+' · No processes started.');
            await reload();
        }catch(e){feedback('hub-global-allocate-result',e.message);}
    });
    $('hub-plan').addEventListener('click',async()=>{
        try {
            const jobs=JSON.parse($('hub-plan-json').value);
            const result=await action('hub/plan',{jobs});
            feedback('hub-plan-result',result.placements.map(p=>
                p.id+': '+(p.capacity_fits
                    ?p.machine_name+(p.suggested_gpus.length
                        ?' · '+p.suggested_gpus.join(', '):'')
                    :'No fit')+
                placementObservedLoad(p)+
                (p.observed_headroom_block?' · Current Start blocked: '+p.observed_headroom_block:'')+
                ' — '+p.reason
            ).join('\n')||'No workloads entered. No changes made.');
        }catch(e){feedback('hub-plan-result',e.message);}
    });

    beesWanGroupUi();
    renderBeesWanGroup();
    $('hub-resource-bundle-add').addEventListener('click',()=>{
        addResourceBundleMember();
        renderResourceBundleMembers();
    });
    $('hub-resource-bundle-queue').addEventListener('click',async()=>{
        if(!state||project==='bees')return;
        try{
            const rows=[...$('hub-resource-bundle-rows').children];
            if(rows.length<2||rows.length>16)
                throw Error('Select 2–16 members.');
            const members=rows.map(row=>{
                const cfg=state.configurations.find(c=>c.active!==false&&isExperimentProject(c.project_id)&&
                    !['bees','ants'].includes(c.project_id)&&c.id===
                    row.querySelector('.hub-bundle-config').value);
                const machine=row.querySelector('.hub-bundle-machine').value;
                if(!cfg||!machine)throw Error('Select a saved configuration and qualified machine for every member.');
                return {configuration_id:cfg.id,expected_revision:cfg.revision,
                    machine_id:machine,
                    resources:JSON.parse(row.querySelector('.hub-bundle-resources').value)};
            });
            if(!confirm('Atomically reserve fixed resources for '+members.length+
                ' independent jobs on the selected machines? Each job requires its own native Start authorization. '+
                'This does not enable distributed training, automatic checkpoint sharing or simultaneous worker starts.'))return;
            const result=await action('hub/resource-bundles',{
                confirm_queue:true,members,
            });
            feedback('hub-resource-bundle-message',
                'Reserved all '+result.members.length+' jobs · bundle '+
                result.bundle_id.slice(-8)+'. No Starts authorized.');
            await reload();
        }catch(error){
            feedback('hub-resource-bundle-message',String(error.message||error));
        }
    });
    $('hub-pipeline-add').addEventListener('click',()=>{
        addPipelineStage();
        renderPipelineStages();
    });
    $('hub-pipeline-predecessor').addEventListener('change',renderPipelineStages);
    $('hub-pipeline-kind').addEventListener('change',display);
    $('hub-pipeline-queue').addEventListener('click',async()=>{
        if(project==='bees'||!state)return;
        try {
            const checkpointPipeline=['tinybrains','courier','bees_native'].includes(project)&&
                $('hub-pipeline-kind').value==='continuation';
            const trialBatch=$('hub-pipeline-kind').value==='batch';
            const configs=state.configurations.filter(c=>c.active!==false&&(checkpointPipeline
                ?c.project_id===project:isExperimentProject(c.project_id)&&
                    !['bees','ants'].includes(c.project_id)));
            const rows=[...$('hub-pipeline-rows').children];
            if(rows.length<2||rows.length>16)
                throw Error('Choose 2–16 jobs for this sequence.');
            const stages=rows.map(row=>{
                const selected=configs.find(c=>
                    c.id===row.querySelector('select').value);
                if(!selected)throw Error('Select a saved configuration for every stage.');
                return {configuration_id:selected.id,
                    expected_revision:selected.revision,
                    resources:JSON.parse(row.querySelector('.hub-pipeline-resources').value),
                    ...(checkpointPipeline&&project==='courier'&&
                        row.querySelector('.hub-pipeline-curriculum').checked
                        ?{continuation_mode:'curriculum'}:{})};
            });
            const predecessor=trialBatch?'':$('hub-pipeline-predecessor').value;
            const question=checkpointPipeline
                ?'Queue '+stages.length+' frozen checkpoint-continuation stages? They share verified checkpoint lineage and original machine.'
                :trialBatch?'Queue '+stages.length+' frozen independent trials? Each is eligible as capacity becomes available.':
                    'Queue '+stages.length+' independent jobs as a frozen sequence? No job inherits any previous checkpoint, machine affinity, optimizer state or evaluation evidence.';
            if(!confirm(question+
                (checkpointPipeline
                    ?' Each stage waits for its predecessor to finish and release capacity.'
                    :trialBatch?'':' Each stage waits for a verified finish or evaluation-driven Stop and capacity release.')+
                ' No work starts without the separate native authorization gates.'))return;
            const result=await action(checkpointPipeline?'hub/pipelines':trialBatch?'hub/trials':'hub/sequences',{
                confirm_queue:true,stages,
                ...(predecessor?(checkpointPipeline
                    ?{continuation_of_job_id:predecessor}
                    :{after_job_id:predecessor}):{}),
            });
            feedback('hub-pipeline-message',
                'Queued '+result.jobs.length+' jobs atomically; no work started. '+
                (trialBatch?'Batch '+result.trial_batch_id.slice(-8)+'. Every trial is independently eligible for capacity.':
                    'Only the first eligible job may request capacity.'));
            await reload();
        }catch(error){
            feedback('hub-pipeline-message',String(error.message||error));
        }
    });
    // Optional resource builder: author only the existing frozen resource
    // request. No lease or native execution is implied by filling the JSON.
    const builderMode=$('hub-build-gpu-mode');
    const updateBuilder=()=>{
        const shared=builderMode.value==='shared';
        $('hub-build-share-vram').disabled=!shared;
        $('hub-build-share-compute').disabled=!shared;
    };
    builderMode.addEventListener('change',updateBuilder);
    $('hub-build-resources').addEventListener('click',()=>{
        try {
            const integer=(id,min,max)=>{
                const value=Number($(id).value);
                if(!Number.isSafeInteger(value)||value<min||value>max)
                    throw Error('Enter a whole number between '+min+' and '+max+' for '+id.replace('hub-build-','')+'.');
                return value;
            };
            const cpus=integer('hub-build-cpus',1,4096);
            const ram_mb=integer('hub-build-ram',128,100000000);
            const gpu_count=integer('hub-build-gpu-count',0,2);
            const mode=builderMode.value;
            if(gpu_count===2&&mode==='shared')
                throw Error('Two-GPU TinyBrains training requires exclusive GPUs; shared mode supports one GPU.');
            const min_gpu_vram_mb=integer('hub-build-gpu-min-vram',0,1000000);
            const raw=$('hub-build-gpu-ids').value.trim();
            const gpus=raw?raw.split(',').map(s=>s.trim()):[];
            if(gpus.some(id=>!/^[a-z][a-z0-9_-]{0,47}$/.test(id))||
                new Set(gpus).size!==gpus.length||
                (gpus.length&&gpus.length!==gpu_count))
                throw Error('GPU IDs must be unique registered identifiers matching the requested GPU count.');
            if(!gpu_count&&(mode==='shared'||min_gpu_vram_mb||gpus.length))
                throw Error('Zero-GPU jobs cannot request GPU memory, IDs or shared allocation.');
            const resources={cpus,ram_mb,gpu_count};
            if(gpu_count){
                resources.gpu_mode=mode;
                if(min_gpu_vram_mb)resources.min_gpu_vram_mb=min_gpu_vram_mb;
                if(gpus.length)resources.gpus=gpus;
                if(mode==='shared') {
                    resources.gpu_vram_mb=integer('hub-build-share-vram',1,1000000);
                    resources.gpu_compute_pct=integer('hub-build-share-compute',1,100);
                }
            }
            $('hub-job-resources').value=JSON.stringify(resources,null,2);
            renderJobMetricSelection();
            feedback('hub-build-message','Resource JSON filled. Review it before queueing; no work was started.');
        }catch(error){
            feedback('hub-build-message',String(error.message||error));
        }
    });
    // A queue confirmation must make the lineage choice explicit. An import
    // can seed a new model but is not a continuation of a Hub predecessor.
    function newLineageWarning(predecessor,parameters) {
        if(predecessor)return '';
        return 'NO PREVIOUS JOB SELECTED.\n\n'+
            'This queues a NEW, independent Hub job, not a continuation '+
            'of a previously queued job.\n'+
            (parameters?.import_checkpoint!==undefined
                ?'This configuration imports a checkpoint as its starting state, '+
                    'which may include learned weights and optimizer state.\n'
                :'It will not resume a previous Hub job checkpoint or optimizer state.\n')+
            '\n';
    }
    function budgetMatchingControl() {
        const input=document.createElement('input');
        input.type='checkbox';
        const label=document.createElement('label');
        label.className='hub-toggle-row';
        label.append(input,' Match budgets across the selected machines');
        return {input,label};
    }
    function distributedBudgetRequest(budgets,matching,field) {
        const ids=budgets.map(item=>item.machine_id);
        if(matching&&ids.some(id=>typeof id!=='string'||!id))
            throw Error('Enter a machine ID on each row to select the machines available for matching.');
        return {[field]:budgets.map(({machine_id,...budget})=>({
            ...budget,...(!matching&&machine_id!==undefined?{machine_id}:{}),
        })),...(matching?{worker_machine_ids:ids}:{})};
    }
    function matchedWorkerSummary(leases) {
        return ' Assigned '+leases.slice(1).map(lease=>lease.machine_id+
            (lease.resources.gpus.length?' ('+lease.resources.gpus.join(', ')+')':' (CPU)'))
            .join(', ')+'.';
    }
    // Distributed groups are frozen and claimed atomically. The operator
    // chooses the CPU/RAM/GPU budgets; endpoint-to-machine identity is never
    // entered by the browser and comes from connected native agents instead.
    const distributedPanel=document.createElement('fieldset');
    distributedPanel.className='hub-distributed-panel';
    const distributedLegend=document.createElement('legend');
    distributedLegend.textContent='Distributed TinyBrains learner + remote collectors';
    const distributedMachine=document.createElement('select');
    const distributedBudgets=document.createElement('textarea');
    distributedBudgets.rows=19;
    distributedBudgets.placeholder='Worker machine IDs and resource budgets';
    const distributedMatch=budgetMatchingControl();
    const distributedDetails=document.createElement('div');
    const distributedFeedback=document.createElement('div');
    const distributedMachineLabel=document.createElement('label');
    distributedMachineLabel.append('Learner machine ',distributedMachine);
    const distributedBudgetsLabel=document.createElement('label');
    distributedBudgetsLabel.append('Remote worker budgets (JSON array) ',distributedBudgets);
    const distributedWeights=document.createElement('input');
    distributedWeights.type='text';
    distributedWeights.placeholder='Optional: 2,8,4 (local, then remotes)';
    const distributedWeightsLabel=document.createElement('label');
    distributedWeightsLabel.append('Fixed rollout action weights (local, then approved remote order) ',distributedWeights);
    function selectedRolloutWeights(count) {
        const raw=distributedWeights.value.trim();
        if(!raw)return {};
        const weights=raw.split(',').map(s=>Number(s.trim()));
        if(weights.length!==count+1||weights.some(w=>!Number.isSafeInteger(w)||w<1||w>1024))
            throw Error('Enter one integer from 1–1024 for the learner and each selected collector.');
        return {rollout_action_weights:weights};
    }
    // Missing software is prepared from the Train workflow, not by copying
    // repositories to Exeter. Queue intent is frozen until that machine's
    // authenticated agent advertises the selected physical listener.
    const preparePanel=document.createElement('div');
    const prepareHost=document.createElement('select');
    const prepareEndpoint=document.createElement('select');
    const prepareCpus=document.createElement('input');
    prepareCpus.type='number';prepareCpus.min='1';prepareCpus.step='1';prepareCpus.value='6';
    prepareCpus.style.width='5em';
    const prepareRam=document.createElement('input');
    prepareRam.type='number';prepareRam.min='128';prepareRam.step='128';prepareRam.value='4096';
    prepareRam.style.width='7em';
    const prepareHostLabel=document.createElement('label');
    prepareHostLabel.append('Collector machine ',prepareHost);
    const prepareEndpointLabel=document.createElement('label');
    prepareEndpointLabel.append('Approved listener ',prepareEndpoint);
    const prepareCpusLabel=document.createElement('label');
    prepareCpusLabel.append('CPUs ',prepareCpus);
    const prepareRamLabel=document.createElement('label');
    prepareRamLabel.append('RAM (MiB) ',prepareRam);
    const prepareStatus=document.createElement('div');
    const prepareQueue=button('Install collector and queue when ready',async()=>{
        const selected=selectedTrainConfiguration('tinybrains');
        if(!selected||!distributedMachine.value||!prepareHost.value||!prepareEndpoint.value)return;
        const cpus=Number(prepareCpus.value),ram_mb=Number(prepareRam.value);
        if(!Number.isSafeInteger(cpus)||cpus<1||
            !Number.isSafeInteger(ram_mb)||ram_mb<128) {
            prepareStatus.textContent='Enter a positive integer CPU and RAM budget.';
            return;
        }
        const ancestor=$('hub-job-predecessor').value;
        const resource=JSON.parse($('hub-job-resources').value);
        if(!confirm(newLineageWarning(ancestor,selected.parameters)+
            'Approve automatic TinyBrains installation on '+prepareHost.value+
            ', followed by queueing one distributed learner on '+distributedMachine.value+
            ' with collector '+prepareEndpoint.value+'? '+
            'The '+cpus+' collector CPUs and '+ram_mb+' MiB are requested only once '+
            'the authenticated agent advertises the exact listener. '+
            'NO training will start until you separately authorize the coordinated group.'))return;
        try {
            const result=await action('hub/distributed/tinybrains/prepare',{
                confirm_prepare:true,
                learner:{configuration_id:selected.id,expected_revision:selected.revision,
                    machine_id:distributedMachine.value,resources:resource,
                    metric_selection:hubDistributedMetricSelection(selectedJobMetrics(),1),
                    ...selectedRolloutWeights(1),
                    ...(ancestor?{continuation_of_job_id:ancestor}:{})},
                collector:{machine_id:prepareHost.value,endpoint:prepareEndpoint.value,
                    resources:{cpus,ram_mb,gpu_count:0},threads:cpus},
            });
            await reload();
            prepareStatus.textContent='Preparation '+result.preparation_id.slice(0,8)+
                ' queued. The Hub will install the simulation and queue the group after native verification.';
        }catch(error){prepareStatus.textContent=String(error.message||error);}
    });
    const preparationRows=document.createElement('div');
    preparePanel.append(prepareHostLabel,prepareEndpointLabel,prepareCpusLabel,
        prepareRamLabel,prepareQueue,prepareStatus,preparationRows);
    const distributedQueue=button('Queue and reserve entire group',async()=>{
        const selected=selectedTrainConfiguration('tinybrains');
        if(!selected||!distributedMachine.value)return;
        try {
            const predecessor=$('hub-job-predecessor').value;
            if(predecessor) {
                const parent=state.jobs.find(j=>j.id===predecessor);
                if(!parent||!parent.capacity_released_at||
                    parent.assigned_machine_id!==distributedMachine.value||
                    !(parent.status==='finished'&&parent.checkpoint_ready_verified===true||
                      parent.status==='stopped'&&parent.checkpoint_stop_verified===true))
                    throw Error('Distributed continuation requires a released, checkpoint-verified learner on this same machine.');
                if(selected.parameters.import_checkpoint!==undefined)
                    throw Error('Save a continuation configuration without the original checkpoint import.');
            }
            const budgets=JSON.parse(distributedBudgets.value);
            const selectedMachine=state.machines.find(m=>m.id===distributedMachine.value);
            if(!Array.isArray(budgets)||!budgets.length||
                (selectedMachine?.tinybrains_rollout_subset!==true&&budgets.length!==
                    selectedMachine?.tinybrains_remote_rollout_endpoints?.length))
                throw Error('Supply the selected remote collector budgets.');
            const resources=JSON.parse($('hub-job-resources').value);
            // The distributed queue must preserve the same Train metrics as
            // ordinary queueing. Prioritize paired collector evidence for
            // a subsequent *advisory* allocation recommendation.
            const metricSelection=hubDistributedMetricSelection(
                selectedJobMetrics(),budgets.length);
            const matching=distributedMatch.input.checked&&!distributedMatch.label.hidden;
            const budgetRequest=distributedBudgetRequest(budgets.map(item=>{
                if(!item||typeof item!=='object'||Array.isArray(item))
                    throw Error('Each collector budget must be a JSON object.');
                const {machine_id,threads,endpoint,...resources}=item;
                return {resources,machine_id,
                    ...(endpoint===undefined?{}:{endpoint}),
                    ...(threads===undefined?{}:{threads})};
            }),matching,'collectors');
            if(!confirm(newLineageWarning(predecessor,selected.parameters)+
                'Queue '+(predecessor?'checkpoint continuation':'new TinyBrains learner')+
                ' on '+distributedMachine.value+
                ' and '+budgets.length+' remotely pinned collectors? All CPU, RAM and GPU'+
                ' reservations will be created together, but no process will start.'+
                (matching?' Budgets may be assigned to a different selected machine than the one on their row.':'')))return;
            const result=await action('hub/distributed/tinybrains',{
                confirm_queue:true,
                learner:{configuration_id:selected.id,expected_revision:selected.revision,
                    machine_id:distributedMachine.value,resources,
                    metric_selection:metricSelection,
                    ...selectedRolloutWeights(budgets.length),
                    ...(predecessor?{continuation_of_job_id:predecessor}:{})},
                ...budgetRequest,
            });
            distributedFeedback.textContent='Queued learner '+result.learner.id+
                ' and '+result.collectors.length+' separate collector jobs. All '+
                result.leases.length+' claims await native receipts and explicit Starts.'+
                (matching?matchedWorkerSummary(result.leases):'');
            await reload();
        }catch(error){distributedFeedback.textContent=String(error.message||error);}
    });
    distributedPanel.append(distributedLegend,distributedMachineLabel,preparePanel,
        distributedBudgetsLabel,distributedWeightsLabel,distributedMatch.label,distributedDetails,distributedQueue,distributedFeedback);
    $('hub-job-queue-actions').insertAdjacentElement('afterend',distributedPanel);
    // Courier reuses the same native group claims, but unlike TinyBrains
    // each remote process trains its own immutable recurrent PPO lineage.
    const courierPanel=document.createElement('fieldset');
    courierPanel.className='hub-distributed-panel';
    const courierLegend=document.createElement('legend');
    courierLegend.textContent='Distributed Courier training';
    const courierMachine=document.createElement('select');
    const courierBudgets=document.createElement('textarea');
    courierBudgets.rows=19;
    courierBudgets.placeholder='Worker machine IDs and resource budgets';
    const courierMatch=budgetMatchingControl();
    const courierDetails=document.createElement('div');
    const courierFeedback=document.createElement('div');
    const courierMachineLabel=document.createElement('label');
    courierMachineLabel.append('Learner machine ',courierMachine);
    const courierBudgetsLabel=document.createElement('label');
    courierBudgetsLabel.append('Remote worker budgets (JSON array) ',courierBudgets);
    const courierQueue=button('Queue and reserve Courier group',async()=>{
        const selected=selectedTrainConfiguration('courier');
        if(!selected||selected.parameters?.remote_lineages!==true||
            !courierMachine.value)return;
        try {
            const budgets=JSON.parse(courierBudgets.value);
            const machine=state.machines.find(item=>item.id===courierMachine.value);
            if(!Array.isArray(budgets)||!budgets.length||
                (machine?.courier_lineage_subset!==true&&budgets.length!==
                    machine?.courier_remote_lineage_endpoints?.length)||
                budgets.some(item=>!item||typeof item!=='object'||
                    Array.isArray(item)))
                throw Error('Provide one CPU/RAM/GPU budget for each selected Courier worker.');
            const resources=JSON.parse($('hub-job-resources').value);
            const matching=courierMatch.input.checked&&!courierMatch.label.hidden;
            if(budgets.some(item=>item.machine_id===courierMachine.value)&&!matching)
                throw Error('Same-machine Courier GPU collectors require explicitly matched machine budgets.');
            const slotBound=budgets.some(item=>Object.hasOwn(item,'endpoint'));
            if(slotBound&&!matching)
                throw Error('Selected Courier listeners require fixed machine binding.');
            const budgetRequest=distributedBudgetRequest(
                budgets.map(({machine_id,endpoint,...resources})=>({
                    resources,machine_id,...(endpoint!==undefined?{endpoint}:{})
                })),matching,'lineages');
            const predecessor=$('hub-job-predecessor').value;
            if(predecessor) {
                const parent=state.jobs.find(job=>job.id===predecessor);
                if(parent?.project_id!=='courier'||!parent.capacity_released_at||
                    parent.assigned_machine_id!==courierMachine.value||
                    !(parent.status==='finished'&&parent.checkpoint_ready_verified===true||
                      parent.status==='stopped'&&parent.checkpoint_stop_verified===true))
                    throw Error('Courier distributed continuation requires a released, verified checkpoint on the original learner machine.');
            }
            const role=selected.parameters.shared_policy===true
                ?' shared-policy collectors':' independent PPO workers';
            const fixedSlots=matching&&selected.parameters.shared_policy===true&&
                budgets.some(item=>state.machines.some(machine=>
                    machine.id===item.machine_id&&machine.courier_lineage_slots?.length>0));
            if(!confirm('Reserve a Courier learner with '+budgets.length+role+
                '? All machine CPU/RAM/GPU claims are atomic; '+
                'no process will Start without a separate native approval.'+
                (fixedSlots
                    ?' Each collector remains bound to its chosen machine and approved PPO slot listener.'
                    :matching
                        ?' Budgets may be matched across the selected machines.'
                        :'')))return;
            const result=await action('hub/distributed/courier',{
                confirm_queue:true,
                learner:{configuration_id:selected.id,expected_revision:selected.revision,
                    machine_id:courierMachine.value,resources,
                    metric_selection:selectedJobMetrics(),
                    ...(predecessor?{continuation_of_job_id:predecessor}:{})},
                ...budgetRequest,
            });
            courierFeedback.textContent='Reserved '+result.lineages.length+
                ' remote PPO lineages and learner '+result.learner.id+
                '. All '+result.leases.length+' independent native leases await receipts.'+
                (matching?matchedWorkerSummary(result.leases):'');
            await reload();
        }catch(error){courierFeedback.textContent=String(error.message||error);}
    });
    courierPanel.append(courierLegend,courierMachineLabel,
        courierBudgetsLabel,courierMatch.label,courierDetails,courierQueue,courierFeedback);
    distributedPanel.insertAdjacentElement('afterend',courierPanel);
    let courierBudgetHost=null;
    function renderCourierDistributedGroup() {
        if(!state)return;
        const selected=selectedTrainConfiguration('courier');
        courierPanel.hidden=project!=='courier'||
            selected?.parameters?.remote_lineages!==true;
        if(courierPanel.hidden)return;
        const shared=selected.parameters.shared_policy===true;
        courierLegend.textContent=shared?'Courier shared-policy learner and collectors'
            :'Courier learner and independent PPO workers';
        const prior=courierMachine.value;
        const machines=state.machines.filter(machine=>
            machine.status==='connected'&&machine.local_executor_enabled&&
            machine.native_preflight_passed&&
            machine.installed_projects?.includes('courier')&&
            machine.courier_remote_lineage_endpoints?.length&&
            (!shared||machine.courier_shared_policy_maps>0));
        refreshSelectOptions(courierMachine, [...machines.map(machine=>new Option(
            (machine.name||machine.id)+' ('+machine.id+') · '+
                machine.courier_remote_lineage_endpoints.length+' approved endpoints',machine.id))]);
        if(machines.some(machine=>machine.id===prior))courierMachine.value=prior;
        const machine=machines.find(item=>item.id===courierMachine.value);
        const endpoints=machine?.courier_remote_lineage_endpoints||[];
        // Each separately leased shared-policy collector can use its own
        // private slot listener and exclusive GPU on the learner machine.
        // The coordinator proves physical identity at native Start.
        const colocated=shared&&machine?.courier_lineage_subset===true&&
            machine.gpus?.length>=2&&
            ['courier','courier_lineage'].every(project=>
                machine.gpu_projects?.includes(project));
        const activeCourierPort=(host,endpoint)=>(state.jobs||[]).some(job=>{
            if(job.project_id!=='courier_lineage'||job.assigned_machine_id!==host.id||
                ['cancelled','finished','stopped'].includes(job.status))return false;
            // A failed collector's private port becomes selectable only
            // after the native terminal lease is explicitly released.
            if(job.status==='failed'&&job.capacity_released_at&&
                state.reservations?.some(lease=>lease.id===job.lease_id&&
                    lease.job_id===job.id&&lease.machine_id===host.id&&
                    lease.status==='released'&&lease.released_at))return false;
            const learner=state.jobs.find(parent=>
                parent.id===job.frozen_parameters?.learner_job_id&&
                parent.project_id==='courier');
            const plan=learner?.frozen_parameters?.remote_lineage_plan;
            const first=learner?.frozen_parameters?.shared_policy===true?0:
                Number.isSafeInteger(learner?.frozen_parameters?.workers)&&
                Array.isArray(plan)&&learner.frozen_parameters.workers>plan.length
                    ?learner.frozen_parameters.workers-plan.length:null;
            const index=first===null?null:job.frozen_parameters?.slot-first;
            const frozen=Array.isArray(plan)&&Number.isSafeInteger(index)&&
                index>=0&&index<plan.length?plan[index]?.endpoint:null;
            const listeners=host.courier_lineage_slots||[];
            const advertised=(listeners.length
                ?listeners.find(item=>item.slot===
                    (job.frozen_parameters?.listener_slot??job.frozen_parameters?.slot))?.endpoint
                :host.courier_lineage_endpoint)||null;
            // A mapped listener changing while its native job remains
            // assigned cannot make the original bound port available.
            return !frozen||!advertised||advertised!==frozen||
                frozen===endpoint;
        });
        const match=endpoints.map((endpoint,i)=>state.machines.filter(host=>
            host.status==='connected'&&!activeCourierPort(host,endpoint)&&
            (host.id!==machine.id||colocated)&&
            (shared&&host.courier_lineage_slots?.length
                ?host.courier_lineage_slots.some(listener=>
                    listener.endpoint===endpoint&&
                    listener.max_shards===machine.courier_remote_max_shards?.[i])
                :host.courier_lineage_endpoint===endpoint&&
                    host.courier_lineage_max_shards===machine.courier_remote_max_shards?.[i])&&
            host.courier_lineage_key_fingerprint===machine.courier_remote_key_fingerprint&&
            (!shared||host.courier_shared_policy_collector===true)&&
            host.installed_projects?.includes('courier_lineage')));
        const subset=machine?.courier_lineage_subset===true;
        courierMatch.label.hidden=!subset;
        const population=selected.parameters.workers;
        const capacity=shared?machine?.courier_shared_policy_maps:Math.max(0,population-1);
        // PPO slots are logical and contiguous. An explicitly chosen
        // endpoint can be any still-approved free native listener, so
        // a second experiment need not wait for listener zero to free.
        const slotPinned=shared&&match.some(hosts=>hosts.some(host=>
            host.courier_lineage_slots?.length>0));
        const entries=match.flatMap((hosts,index)=>
            hosts.length===1?[{host:hosts[0],endpoint:endpoints[index]}]:[]);
        // Only the selected map/lineage population is being reserved.
        // Extra advertised listeners are not additional resource claims.
        const selectedEntries=entries.slice(0,capacity);
        const available=selectedEntries.map(entry=>entry.host);
        courierMatch.label.lastChild.textContent=slotPinned
            ?' Bind each budget to its selected approved endpoint and machine'
            :' Match budgets across the selected machines';
        const budgetHost=machine?machine.id+':'+subset+':'+shared+':'+colocated+
            ':'+selectedEntries.map(entry=>entry.host.id+'@'+entry.endpoint).join(';'):null;
        if(courierBudgetHost!==budgetHost) {
            const local=colocated&&available.some(host=>host.id===machine.id);
            const repeated=available.some(host=>
                available.filter(other=>other.id===host.id).length>1);
            // Selected-machine mode is mandatory for a local collector:
            // plain remote endpoint budgets cannot authorize self-hosting.
            courierMatch.input.checked=Boolean(local||repeated||slotPinned);
            courierBudgetHost=subset&&!available.length?null:budgetHost;
            courierBudgets.value=JSON.stringify(
                selectedEntries.map(({host:worker,endpoint})=>
                    ({...(subset?{machine_id:worker.id}:{}),
                        ...(slotPinned?{endpoint}:{}),cpus:2,ram_mb:4096,
                        ...(subset&&(worker.id===machine.id||
                            available.filter(other=>other.id===worker.id).length>1||
                            worker.courier_lineage_slots?.length&&
                                worker.gpu_projects?.includes('courier_lineage')&&
                                worker.gpus?.length)
                            ?{gpu_count:1,gpu_mode:'exclusive'}
                            :{gpu_count:0})})),
                null,2);
        }
        const localCount=available.filter(host=>host.id===machine?.id).length;
        const remoteIds=available.filter(host=>host.id!==machine?.id)
            .map(host=>host.id);
        const localCapacity=localCount<=1||
            colocated&&machine?.courier_lineage_slots?.length>=localCount&&
            machine?.gpus?.length>localCount;
        const remoteCapacity=[...new Set(remoteIds)].every(id=>{
            const members=available.filter(host=>host.id===id);
            if(members.length<=1)return true;
            const host=members[0];
            return shared&&host.gpu_projects?.includes('courier_lineage')&&
                host.gpus?.length>=members.length&&
                host.courier_lineage_slots?.length>=members.length;
        });
        const needsRemotePpoSettings=!shared&&
            Object.keys(selected.parameters.design_overrides||{}).some(key=>
                key.startsWith('training.'));
        const ppoReady=!needsRemotePpoSettings||
            machine?.courier_remote_ppo_settings===true&&
            available.every(host=>host.courier_lineage_remote_ppo_settings===true);
        const ppoBlockers=needsRemotePpoSettings?[
            ...(machine?.courier_remote_ppo_settings===true?[]:
                machine?[machine]:[]),
            ...available.filter(host=>host.courier_lineage_remote_ppo_settings!==true),
        ].filter((host,index,array)=>array.findIndex(item=>item.id===host.id)===index)
            .map(host=>{
                const report=state.machine_software?.[host.id]?.courier;
                const installed=state.machine_active_software?.[host.id]?.courier;
                const latest=state.software_release_catalog?.components?.courier;
                const label=(host.name||host.id)+' ('+host.id+')';
                if(report?.status==='failed')
                    return label+': Courier update failed'+
                        (report.message?' — '+report.message:'');
                if(!latest)
                    return label+': Courier update release unavailable'+
                        (state.software_release_catalog?.errors?.courier
                            ?' — '+state.software_release_catalog.errors.courier:'');
                if(latest.activation_ready===false)
                    return label+': new backend release is staged but the Hub has not yet safely activated its own matching source'+
                        (state.automation?.enabled&&!state.automation?.resume_after_restart
                            ?' (unattended scheduling is armed without restart recovery)':'');
                if(report&&['waiting','staged','activating'].includes(report.status))
                    return label+': updater '+report.status+
                        (report.message?' — '+report.message:'');
                if(installed?.version!==latest.version)
                    return label+': installed Courier release differs from Hub latest; check this machine\'s updater service or scheduled task';
                return label+': latest Courier release is recorded but PPO capability is not advertised; inspect the installed backend and restart the native agent';
            }):[];
        const ready=Boolean(machine&&state.projects.some(p=>p.id==='courier_lineage')&&
            capacity>0&&available.length>0&&localCapacity&&remoteCapacity&&ppoReady&&
            (subset||capacity>=endpoints.length&&available.length===endpoints.length));
        courierQueue.disabled=!ready;
        courierDetails.textContent=ready
            ?'Available '+(shared?'collectors':'PPO workers')+': '+available.map(host=>host.id).join(', ')+
                (subset?'. Keep the machines you want to allocate.':'. Supply one budget per worker in the listed order.')+
                (shared
                    ?' Each collector gets at least one whole map.'+
                        (slotPinned?' Several collectors may share a GPU-capable host'+
                            ' only with unique slot listeners and independent exclusive GPUs.'+
                            ' Keep slot-to-machine binding checked for repeated hosts.':'')
                    :' Leave at least one PPO lineage on the learner.')
            :!ppoReady
                ?'Courier PPO settings capability is missing. '+
                    ppoBlockers.join(' · ')+
                    '. Training will remain blocked until authenticated workers advertise this feature.'
                :'Register the Courier lineage project and connect the approved workers.';
    }
    courierMachine.addEventListener('change',renderCourierDistributedGroup);
    let distributedBudgetHost=null;
    function renderDistributedGroup() {
        renderCourierDistributedGroup();
        if(!state)return;
        const selected=selectedTrainConfiguration('tinybrains');
        distributedPanel.hidden=project!=='tinybrains'||!selected;
        if(distributedPanel.hidden)return;
        const prior=distributedMachine.value;
        const machines=state.machines.filter(m=>m.status==='connected'&&
            ['linux','win32'].includes(m.agent_platform)&&
            m.local_executor_enabled&&m.native_preflight_passed&&
            m.tinybrains_profiles?.[selected.parameters.profile]===
                selected.parameters.profile_sha256&&
            m.tinybrains_remote_rollout_profiles?.includes(selected.parameters.profile)&&
            (selected.parameters.device!=='cpu'||m.tinybrains_remote_cpu_learner===true&&
                m.tinybrains_cpu_fallback_profiles?.includes(selected.parameters.profile))&&
            m.tinybrains_remote_rollout_endpoints?.length);
        refreshSelectOptions(distributedMachine, [...machines.map(m=>new Option(
            (m.name||m.id)+' ('+m.id+') · '+
                m.tinybrains_remote_rollout_endpoints.length+' collectors',m.id))]);
        if(machines.some(m=>m.id===prior))distributedMachine.value=prior;
        const machine=machines.find(m=>m.id===distributedMachine.value);
        const endpoints=machine?.tinybrains_remote_rollout_endpoints||[];
        const subset=machine?.tinybrains_rollout_subset===true;
        // A base-only worker is a candidate for installing a collector,
        // never a ready collector. The exact listener is chosen only from
        // this learner's approved remote endpoint list.
        const pending=(state.tinybrains_preparations||[]).filter(p=>p.status==='pending');
        const candidates=state.machines.filter(host=>
            host.status==='connected'&&host.agent_enrolled&&
            host.local_executor_enabled&&host.id!==machine?.id&&
            !host.installed_projects?.includes('tinybrains_rollout'));
        const oldHost=prepareHost.value,oldEndpoint=prepareEndpoint.value;
        refreshSelectOptions(prepareHost, [...candidates.map(host=>
            new Option(host.name+' ('+host.id+')',host.id))]);
        if(candidates.some(host=>host.id===oldHost))prepareHost.value=oldHost;
        const used=new Set(pending.filter(p=>p.collector.machine_id===prepareHost.value)
            .map(p=>p.collector.endpoint));
        const permitted=endpoints.filter(endpoint=>!used.has(endpoint));
        refreshSelectOptions(prepareEndpoint, [...permitted.map(endpoint=>
            new Option(endpoint,endpoint))]);
        if(permitted.includes(oldEndpoint))prepareEndpoint.value=oldEndpoint;
        preparePanel.hidden=!machine||!candidates.length||!permitted.length||
            !machine.tinybrains_rollout_subset;
        prepareQueue.disabled=preparePanel.hidden||!prepareHost.value||!prepareEndpoint.value;
        preparationRows.replaceChildren();
        for(const plan of (state.tinybrains_preparations||[]).slice(-12).reverse()) {
            const line=document.createElement('div');
            const job=plan.learner_job_id?' · learner '+plan.learner_job_id.slice(0,8):'';
            line.append(document.createTextNode(
                'TinyBrains '+plan.status+' · '+plan.collector.machine_id+
                ' '+plan.collector.endpoint+job+
                ' · '+plan.reason));
            if(plan.status==='pending')
                line.append(button('Cancel preparation',async()=>{
                    if(!confirm('Cancel this unstarted TinyBrains queue request? Already installed software is retained.'))return;
                    try {
                        await action('hub/distributed/tinybrains/cancel-prepare',{
                            preparation_id:plan.id,confirm_cancel:true,
                        });await reload();
                    }catch(error){prepareStatus.textContent=error.message;}
                }));
            preparationRows.append(line);
        }
        const offers=endpoints.map(endpoint=>({endpoint,hosts:state.machines.filter(host=>
            host.status==='connected'&&host.id!==machine.id&&
            (host.tinybrains_rollout_endpoint===endpoint||
                host.tinybrains_rollout_slots?.some(slot=>slot.endpoint===endpoint))&&
            host.tinybrains_rollout_key_fingerprint===machine.tinybrains_remote_key_fingerprint&&
            host.installed_projects?.includes('tinybrains_rollout'))}));
        const occupied=new Set(),uncertainHosts=new Set();
        for(const job of state.jobs||[]) {
            if(job.project_id!=='tinybrains_rollout'||!job.assigned_machine_id||
                ['cancelled','finished','stopped'].includes(job.status)||
                job.status==='failed'&&job.capacity_released_at)continue;
            const host=state.machines.find(m=>m.id===job.assigned_machine_id);
            const listener=host?.tinybrains_rollout_slots?.find(item=>
                item.slot===job.frozen_parameters?.listener_slot);
            const endpoint=job.rollout_endpoint||listener?.endpoint||
                host?.tinybrains_rollout_endpoint;
            if(endpoint)occupied.add(endpoint);
            else uncertainHosts.add(job.assigned_machine_id);
        }
        const free=offers.filter(item=>item.hosts.length===1&&
            !occupied.has(item.endpoint)&&!uncertainHosts.has(item.hosts[0].id));
        // A single distributed run still has one collector per remote host.
        // Two independent runs may use different idle ports on that host.
        const chosen=new Set();
        const available=free.filter(item=>{
            const id=item.hosts[0].id;
            if(chosen.has(id))return false;
            chosen.add(id);
            return true;
        });
        const slotsUsed=available.some(item=>
            item.hosts[0].tinybrains_rollout_slots?.length);
        distributedMatch.label.hidden=!subset||slotsUsed;
        if(distributedMatch.label.hidden)distributedMatch.input.checked=false;
        const budgetHost=machine?machine.id+':'+subset+':'+
            available.map(item=>item.endpoint).join('|'):null;
        if(distributedBudgetHost!==budgetHost) {
            distributedMatch.input.checked=false;
            distributedBudgetHost=budgetHost;
            distributedBudgets.value=JSON.stringify((subset?available:offers).map(item=>{
                const host=item.hosts[0];
                if(!host)return {cpus:2,ram_mb:4096,gpu_count:0};
                return {
                    ...(subset?{machine_id:host.id}:{}),
                    ...(slotsUsed?{endpoint:item.endpoint}:{}),
                    cpus:2,ram_mb:4096,gpu_count:0,
                };
            }),null,2);
        }
        const ready=Boolean(machine&&
            state.projects.some(p=>p.id==='tinybrains_rollout')&&
            available.length>0&&(subset||available.length===endpoints.length));
        distributedQueue.disabled=!ready;
        distributedDetails.textContent=ready
            ?'Available collectors: '+available.map(item=>
                item.hosts[0].id+' ['+item.endpoint+']').join(', ')+
                (subset?'. One free listener per selected machine is proposed. ':
                    '. All approved endpoints must be reserved. ')+
                'Adjust CPU/RAM/GPU budgets; different learners can reserve other free ports on the same host.'+
                ' '+available.map(({hosts:[host]})=>{
                    const gpuIds=(host.gpus||[]).map(g=>g.id);
                    return host.gpu_projects?.includes('tinybrains_rollout')&&gpuIds.length
                        ?host.id+' GPU inference available: '+gpuIds.join(', ')+
                            ' (set gpu_count: 1, gpu_mode: "exclusive"'+
                            (host.gpu_shared_projects?.includes('tinybrains_rollout')
                                ?' or gpu_mode: "shared", gpu_vram_mb: 2048, gpu_compute_pct: 50'
                                :'')+' and optionally gpus: ["'+gpuIds[0]+'"]).'
                        :host.id+' currently has no eligible configured TinyBrains collector GPU.';
                }).join(' ')
            :'No eligible unreserved TinyBrains collector listener. Check the rollout project, enrolled workers, endpoints and existing group reservations.';
    }
    function editQueuedJob(job) {
        const dialog=document.createElement('dialog');
        dialog.style.maxWidth='min(720px, 92vw)';
        dialog.style.width='100%';
        const heading=document.createElement('h3');
        heading.textContent='Edit queued job — '+hubJobLabel(job);
        const note=document.createElement('p');
        note.className='muted';
        const grouped=job.distributed_rollout_managed||job.distributed_courier_managed;
        note.textContent=grouped?
            'Select a saved Design revision for this unstarted group. Existing collector and learner resource allocations remain unchanged.':
            'Select a saved Design revision and resource budget. Saving releases any existing standalone claim; coordinate capacity again before starting. The predecessor and queue position are preserved.';
        const makeField=(title,control)=>{
            const label=document.createElement('label');
            label.style.display='block';label.style.marginBottom='12px';
            label.append(document.createTextNode(title),control);
            control.style.width='100%';
            return label;
        };
        const configs=state.configurations.filter(c=>c.active!==false&&c.project_id===job.project_id);
        const configuration=document.createElement('select');
        const original=configs.find(c=>c.id===job.configuration_id&&c.revision===job.configuration_revision);
        configuration.append(new Option('Choose a saved Design revision',''));
        for(const c of configs)configuration.append(new Option(c.name+' · revision '+c.revision,c.id));
        configuration.value=original?.id||'';
        if(!original)note.textContent+=' The original frozen Design revision is no longer available in Design; choose a current saved revision explicitly.';
        const name=document.createElement('input');
        name.type='text';name.maxLength=100;name.value=job.run_name||'';
        const resources=document.createElement('textarea');
        resources.rows=9;resources.value=JSON.stringify(job.resources,null,2);
        resources.readOnly=Boolean(grouped);
        const message=document.createElement('p');message.setAttribute('role','status');
        const controls=document.createElement('div');controls.className='hub-controls';
        const cancel=button('Cancel',()=>dialog.close());
        const save=button('Save changes',async()=>{
            const selected=configs.find(c=>c.id===configuration.value);
            if(!selected){message.textContent='Choose a saved Design revision.';return;}
            save.disabled=true;cancel.disabled=true;
            try {
                const result=await action('hub/jobs/edit',{
                    job_id:job.id,confirm_edit:true,
                    expected_configuration_sha256:job.configuration_sha256,
                    expected_lease_id:job.lease_id||null,expected_edited_at:job.edited_at||null,
                    configuration_id:selected.id,expected_revision:selected.revision,
                    resources:JSON.parse(resources.value),run_name:name.value.trim(),
                });
                dialog.close();
                feedback('hub-job-message','Queued job updated.'+
                    (result.claim_released?' Previous claim released; coordinate capacity again.':' No training was started.'));
                await reload();
            }catch(error){message.textContent=String(error.message||error);}
            finally {save.disabled=false;cancel.disabled=false;}
        });
        controls.append(save,cancel);
        dialog.append(heading,note,makeField('Saved configuration',configuration),
            makeField('Run name (optional)',name),makeField('Requested resources (JSON)',resources),
            controls,message);
        dialog.addEventListener('close',()=>dialog.remove(),{once:true});
        document.body.append(dialog);dialog.showModal();
    }

    function appendBeesOpponentControls(cell,job) {
        if(job.project_id!=='bees_native'||!job.assigned_machine_id||job.evaluation_history_only)return;
        const controls=document.createElement('div');
        controls.className='hub-controls';
        controls.append(button('Save evaluation opponent',()=>openSavedEvaluationCheckpointDialog(job)));
        if(job.frozen_parameters?.curriculum_training_opponents||job.frozen_parameters?.curriculum_evaluation_opponents)
            controls.append(button('Manage automatic opponents',()=>openCurriculumOpponentDialog(job)));
        cell.append(controls);
    }
    function openSavedEvaluationCheckpointDialog(job) {
        const dialog=document.createElement('dialog');
        const heading=document.createElement('h3');
        heading.textContent='Save evaluation opponent — '+hubJobLabel(job);
        const note=document.createElement('p');
        const choices=document.createElement('select'),message=document.createElement('p');
        const retained=document.createElement('p');
        message.setAttribute('role','status');
        const save=button('Save selected checkpoint',async()=>{
            if(!choices.value)return;
            save.disabled=true;refresh.disabled=true;
            try {
                const row=JSON.parse(choices.value);
                const result=await action('hub/bees/saved-opponents',{job_id:job.id,
                    step:row.step,model_sha256:row.model_sha256});
                render(result);
                message.textContent='Saved checkpoint '+result.saved.step.toLocaleString()+
                    ' ('+result.saved.model_sha256.slice(0,12)+').';
            }catch(error){message.textContent=String(error.message||error);}
            finally{refresh.disabled=false;save.disabled=!choices.value;}
        });
        const refresh=button('Refresh',load);
        function render(data) {
            const known=new Set(data.checkpoints.map(row=>row.model_sha256));
            choices.replaceChildren(...data.candidates.filter(row=>!known.has(row.model_sha256)).map(row=>
                new Option('Checkpoint '+row.step.toLocaleString()+' · '+row.model_sha256.slice(0,12),JSON.stringify(row))));
            retained.textContent='Saved: '+(data.checkpoints.map(row=>row.step.toLocaleString()).join(', ')||'none');
            note.textContent='Retain an already exported training checkpoint without interrupting training. '+
                'Saved models are available for manual evaluation selection. '+(data.automatic_enabled
                    ?data.automatic_supported
                        ?'They also enter this run’s automatic evaluation pool at the next evaluation queue boundary.'
                        :'This run has an older frozen runtime. Its automatic evaluation pool will use saved models after a compatible continuation with the updated runtime.'
                    :'This run does not use automatic evaluation opponents.');
            save.disabled=!choices.value;
            if(!data.candidates.length)message.textContent='No verified ordinary training checkpoints are available yet.';
        }
        async function load() {
            save.disabled=true;refresh.disabled=true;
            try {
                const response=await fetch('/api/hub/bees/saved-opponents?job_id='+encodeURIComponent(job.id),{cache:'no-store'});
                const data=await response.json();
                if(!response.ok)throw Error(data.error||'Checkpoint inventory unavailable');
                message.textContent='';render(data);
            }catch(error){message.textContent=String(error.message||error);}
            finally{refresh.disabled=false;}
        }
        dialog.append(heading,note,choices,retained,refresh,save,button('Close',()=>dialog.close()),message);
        dialog.addEventListener('close',()=>dialog.remove(),{once:true});
        document.body.append(dialog);dialog.showModal();void load();
    }
    function openCurriculumOpponentDialog(job) {
        const dialog=document.createElement('dialog');
        dialog.style.width='min(900px, 90vw)';
        dialog.style.maxHeight='85vh';
        dialog.style.overflow='auto';
        const heading=document.createElement('h3');
        heading.textContent='Automatic opponents — '+hubJobLabel(job);
        const note=document.createElement('p');
        note.textContent='Retain the newest checkpoints up to each limit. Pin older models to protect them from eviction; exclude a model to remove it persistently. Checkpoints and completed evaluations are never deleted. Changes apply at the next policy publication or evaluation queue boundary.';
        const content=document.createElement('div'),message=document.createElement('p');
        message.setAttribute('role','status');
        let snapshot=null,readControls=null;
        const controls=document.createElement('div');controls.className='hub-controls';
        const refresh=button('Refresh',load);
        const save=button('Save pool changes',async()=>{
            if(!snapshot||!readControls)return;
            save.disabled=true;refresh.disabled=true;
            try {
                const result=await action('hub/curriculum-opponents',{job_id:job.id,
                    revision:snapshot.revision,controls:readControls()});
                render(result);
                message.textContent='Pool controls saved.';
            }catch(error){message.textContent=String(error.message||error);}
            finally{save.disabled=false;refresh.disabled=false;}
        });
        save.disabled=true;
        controls.append(refresh,save,button('Close',()=>dialog.close()));
        function render(data) {
            snapshot=data;content.replaceChildren();
            const stage=document.createElement('p');
            stage.textContent='Stage '+data.stage+' · last snapshot/stage step '+data.step.toLocaleString();
            content.append(stage);
            const readers={};
            for(const name of ['training','evaluation']) {
                const pool=data.controls[name];
                if(!pool.limit){readers[name]=()=>pool;continue;}
                const section=document.createElement('fieldset');
                const legend=document.createElement('legend');
                legend.textContent=(name==='training'?'Training':'Evaluation')+' — '+data.retained[name].length+' retained';
                section.append(legend);
                const label=document.createElement('label');
                const limit=document.createElement('input');
                limit.type='number';limit.min='1';limit.max='64';limit.step='1';limit.value=String(pool.limit);
                label.append(document.createTextNode('Maximum opponents '),limit);section.append(label);
                const table=document.createElement('table');
                const header=document.createElement('tr');
                for(const title of ['Checkpoint','Step','SHA-256','Status','Pin','Exclude']) {
                    const th=document.createElement('th');th.textContent=title;header.append(th);
                }
                table.append(header);
                const rows=[];
                const unique=[...new Map(data.entries.filter(row=>name==='evaluation'||row.completed_stage!==null||row.periodic===true)
                    .map(row=>[row.model_sha256,row])).values()]
                    .sort((a,b)=>b.step-a.step||(b.completed_stage??-1)-(a.completed_stage??-1));
                for(const row of unique) {
                    const tr=document.createElement('tr'),sha=row.model_sha256;
                    for(const value of [row.periodic===true?'Periodic checkpoint':row.completed_stage===null?'Saved checkpoint':
                        row.completed_stage?'After stage '+row.completed_stage:'Initial policy',
                        row.step.toLocaleString(),sha.slice(0,12),pool.excluded.includes(sha)?'Excluded':
                        data.retained[name].includes(sha)?'Retained':'Archived']) {
                        const td=document.createElement('td');td.textContent=value;tr.append(td);
                    }
                    const pin=document.createElement('input'),exclude=document.createElement('input');
                    for(const [input,selected,title] of [[pin,pool.pinned,'Pin'],[exclude,pool.excluded,'Exclude']]) {
                        input.type='checkbox';input.checked=selected.includes(sha);
                        input.setAttribute('aria-label',title+' '+sha.slice(0,12));
                        const td=document.createElement('td');td.append(input);tr.append(td);
                    }
                    pin.addEventListener('change',()=>{if(pin.checked)exclude.checked=false;});
                    exclude.addEventListener('change',()=>{if(exclude.checked)pin.checked=false;});
                    table.append(tr);rows.push({sha,pin,exclude});
                }
                section.append(table);content.append(section);
                readers[name]=()=>({limit:Number(limit.value),
                    pinned:rows.filter(r=>r.pin.checked).map(r=>r.sha),
                    excluded:rows.filter(r=>r.exclude.checked).map(r=>r.sha)});
            }
            readControls=()=>({schema_version:1,training:readers.training(),evaluation:readers.evaluation()});
            save.disabled=!data.entries.length;
        }
        async function load() {
            save.disabled=true;refresh.disabled=true;
            try {
                const response=await fetch('/api/hub/curriculum-opponents?job_id='+encodeURIComponent(job.id),{cache:'no-store'});
                const data=await response.json();
                if(!response.ok)throw Error(data.error||'Opponent archive unavailable.');
                render(data);message.textContent='';
            }catch(error){message.textContent=String(error.message||error);}
            finally{refresh.disabled=false;}
        }
        dialog.append(heading,note,content,controls,message);
        dialog.addEventListener('close',()=>dialog.remove(),{once:true});
        document.body.append(dialog);dialog.showModal();void load();
    }
    async function duplicateJobIntoTrain(job,workers) {
        const saved=frozenTrainConfiguration(job);
        if(!saved)throw Error('This job has no supported frozen configuration to duplicate.');
        const resourceCopy=member=>{
            const budget=structuredClone(member.resources);
            const lease=state.reservations.find(l=>l.id===member.lease_id);
            if(budget.gpu_count&&lease?.resources?.gpus?.length===budget.gpu_count)
                budget.gpus=lease.resources.gpus.slice();
            return budget;
        };
        const learner=job.assigned_machine_id||job.continuation_machine_id;
        let budgets=null,matching=false,distributed=null;
        if(job.distributed_rollout_managed||job.distributed_courier_managed) {
            distributed=job.project_id==='tinybrains'?'tinybrains':'courier';
            const host=state.machines.find(m=>m.id===learner);
            if(!host||!workers.length||workers.some(w=>!w.assigned_machine_id))
                throw Error('Original distributed machine assignments are unavailable.');
            const subset=distributed==='tinybrains'?host.tinybrains_rollout_subset:
                host.courier_lineage_subset;
            const shared=job.frozen_parameters?.shared_policy===true;
            budgets=workers.map(worker=>{
                const machine=state.machines.find(m=>m.id===worker.assigned_machine_id);
                if(!machine)throw Error('Original collector machine is no longer registered.');
                const budget=resourceCopy(worker);
                if(subset)budget.machine_id=worker.assigned_machine_id;
                if(distributed==='tinybrains') {
                    budget.threads=worker.frozen_parameters.threads;
                    const endpoint=worker.rollout_endpoint||
                        machine.tinybrains_rollout_slots?.find(slot=>slot.slot===
                            worker.frozen_parameters.listener_slot)?.endpoint||
                        machine.tinybrains_rollout_endpoint;
                    if(subset&&endpoint)budget.endpoint=endpoint;
                }else if(shared&&subset) {
                    const endpoint=machine.courier_lineage_slots?.find(slot=>slot.slot===
                        (worker.frozen_parameters.listener_slot??worker.frozen_parameters.slot))?.endpoint;
                    if(endpoint){budget.endpoint=endpoint;matching=true;}
                }
                if(distributed==='courier'&&worker.assigned_machine_id===learner)
                    matching=true;
                return budget;
            });
        }
        const configurationSelect=$('hub-job-configuration');
        for(const option of [...configurationSelect.options])
            if(option.value.startsWith('frozen-job:'))option.remove();
        configurationSelect.add(new Option(saved.name+' · frozen job '+job.id.slice(0,8),saved.id));
        configurationSelect.value=saved.id;
        const predecessor=job.continuation_of_job_id||job.after_job_id;
        const canReusePredecessor=predecessor&&
            [...$('hub-job-predecessor').options].some(o=>o.value===predecessor);
        $('hub-job-predecessor').value=canReusePredecessor?predecessor:'';
        $('hub-job-run-name').value='';
        $('hub-job-resources').value=JSON.stringify(resourceCopy(job),null,2);
        const availableMachine=[...$('hub-job-machine').options].some(o=>o.value===learner);
        $('hub-job-machine').value=availableMachine?learner:'';
        jobMetricChoicesByProject.set(project,new Set(job.metric_selection||[]));
        saveView();
        renderJobMetricSelection();
        renderCurriculumChoice();
        renderDistributedGroup();
        if(distributed) {
            const select=distributed==='tinybrains'?distributedMachine:courierMachine;
            if(![...select.options].some(o=>o.value===learner))
                throw Error('Original learner is not currently eligible. Select an available learner first.');
            select.value=learner;
            renderDistributedGroup();
            if(distributed==='tinybrains'){
                distributedMatch.input.checked=false;
                distributedBudgets.value=JSON.stringify(budgets,null,2);
                distributedWeights.value=(job.frozen_parameters?.rollout_action_weights||[]).join(',');
            }else{
                courierMatch.input.checked=matching;
                courierBudgets.value=JSON.stringify(budgets,null,2);
            }
        }
        selectTab('train');
        feedback('hub-job-message',
            'Original frozen configuration loaded into Train without saving a Design. Review configuration, machine and budgets before queueing. '+
            (predecessor&&!canReusePredecessor
                ?'The original predecessor is not currently eligible; reselect a verified predecessor before queueing a continuation. '
                :canReusePredecessor
                    ?'The original predecessor is selected; verify its checkpoint before queueing. ':'')+
            'No job was started.');
        $('hub-job-resources').scrollIntoView({block:'center'});
    }
    $('hub-job-configuration').addEventListener('change',()=>{
        const select=$('hub-job-configuration');
        if(!select.value.startsWith('frozen-job:'))
            for(const option of [...select.options])
                if(option.value.startsWith('frozen-job:'))option.remove();
        renderJobMetricSelection();
        renderDistributedGroup();
        renderBeesWanGroup();
    });
    $('hub-job-resources').addEventListener('change',renderJobMetricSelection);
    distributedMachine.addEventListener('change',renderDistributedGroup);
    prepareHost.addEventListener('change',renderDistributedGroup);
    const curriculumChoiceLabel=document.createElement('label');
    const curriculumChoice=document.createElement('input');
    curriculumChoice.type='checkbox';
    curriculumChoiceLabel.className='hub-curriculum-choice';
    curriculumChoiceLabel.append(curriculumChoice,
        document.createTextNode(' Curriculum transition: keep the trained model while changing compatible Courier environment settings (food, energy, map size and difficulty). Policy-interface changes require migration.'));
    $('hub-job-predecessor').closest('label')
        .insertAdjacentElement('afterend',curriculumChoiceLabel);
    function renderCurriculumChoice() {
        curriculumChoiceLabel.hidden=project!=='courier'||
            !$('hub-job-predecessor').value;
        if(curriculumChoiceLabel.hidden)curriculumChoice.checked=false;
    }
    $('hub-job-predecessor').addEventListener('change',renderCurriculumChoice);
    $('hub-job-queue').addEventListener('click',async()=>{
        const selected=selectedTrainConfiguration();
        if(!selected){
            feedback('hub-job-message','Save a configuration in Design first.');
            return;
        }
        const predecessor=$('hub-job-predecessor').value;
        const curriculum=Boolean(predecessor&&project==='courier'&&
            curriculumChoice.checked);
        const parent=state.jobs.find(j=>j.id===predecessor);
        const prequeue=Boolean(parent&&!parent.capacity_released_at);
        const wanToLocal=project==='bees_native'&&parent?.frozen_parameters?.wan_actors>0;
        if(project==='tinybrains') {
            const parameters=selected.parameters;
            if(predecessor&&parameters.import_checkpoint!==undefined) {
                feedback('hub-job-message',
                    'A TinyBrains checkpoint continuation cannot import a separate seed. '+
                    'Select a saved configuration without import_checkpoint.');
                return;
            }
            if(!predecessor&&parameters.import_checkpoint===undefined) {
                const matching=state.machines.filter(machine=>
                    machine.status==='connected'&&
                    machine.tinybrains_profiles?.[parameters.profile]===
                        parameters.profile_sha256);
                if(matching.length&&matching.every(machine=>
                    machine.tinybrains_required_import_profiles?.includes(parameters.profile))) {
                    feedback('hub-job-message',
                        'This TinyBrains profile needs an approved seed checkpoint for a new run. '+
                        'Select a verified predecessor or save a configuration with an approved import.');
                    return;
                }
            }
        }
        const environmentWarning=project==='bees_native'
            ?selected.parameters.curriculum
                ?'Bees curriculum: '+selected.parameters.curriculum.stages.length+
                    ' stage(s) · '+selected.parameters.max_steps.toLocaleString()+' learning steps.\n\n'
                :!(selected.parameters.environment_args||[]).length
                    ?'NO CURRICULUM OR ENVIRONMENT OVERRIDES. This run uses Unity scenario defaults.\n\n'
                    :'No staged curriculum. This run uses the saved fixed environment overrides.\n\n'
            :'';
        if(!confirm(newLineageWarning(predecessor,selected.parameters)+environmentWarning+
            (wanToLocal?'Resume on the original learner without remote actors using its current compatible installed runtime. Enable automatic local collectors if none are configured; two reserved GPUs use separate inference. Training settings and checkpoint lineage remain pinned.\n\n':'')+
            'Freeze '+selected.name+' revision '+selected.revision+
            ($('hub-job-run-name').value.trim()
                ?' as run "'+$('hub-job-run-name').value.trim()+'"':'')+
            (curriculum?' as a curriculum transition from the selected predecessor':
                predecessor?' as an exact continuation of the selected predecessor':
                ' as a new independent run')+
            '? '+(prequeue
                ?'This stage remains blocked until its predecessor FINISHES and capacity is released. Stops and failures do not auto-advance it. '
                :'')+
            'Queueing alone does not authorize execution.'))return;
        try{
            const metrics=selectedJobMetrics();
            const job=await action('hub/jobs',{
                configuration_id:selected.id,expected_revision:selected.revision,
                resources:JSON.parse($('hub-job-resources').value),
                ...($('hub-job-run-name').value.trim()
                    ?{run_name:$('hub-job-run-name').value.trim()}:{}),
                // [] explicitly suppresses inherited defaults for this job.
                metric_selection:metrics,
                ...(predecessor?{continuation_of_job_id:predecessor}:{}),
                ...(wanToLocal?{use_current_bees_runtime:true}:{}),
                ...(curriculum?{continuation_mode:'curriculum'}:{}),
            });
            $('hub-job-run-name').value='';
            feedback('hub-job-message',job.status==='waiting_predecessor'
                ?'Prequeued stage '+job.id+'. It cannot claim capacity or start until the predecessor finishes and releases capacity.'
                :'Queued job '+job.id+'. Coordinate capacity before explicitly authorizing native execution.');
            await reload();
        }catch(e){feedback('hub-job-message',e.message);}
    });
    async function allocateJob(jobIds=null) {
        const requestedIds=jobIds||state.jobs.filter(j=>
            j.project_id===project&&j.status==='waiting_adapter'&&!j.lease_id).map(j=>j.id);
        const count=requestedIds.length;
        const showResult=(id,message)=>{
            capacityAllocationMessages.set(id,message);
            const element=$('hub-capacity-result-'+id);
            if(element){element.textContent=message;element.hidden=!message;}
        };
        if(!count){
            feedback('hub-job-allocate-message','No unclaimed queued jobs.');
            return;
        }
        if(!confirm('Coordinate Hub capacity for '+count+' queued '+project+
            ' job(s)? This will create durable advisory claims, NOT enforce resource limits or start work.'))return;
        try{
            const chosen=jobIds?.length===1 ?$('hub-job-machine').value:'';
            const result=await action('hub/jobs/allocate',{
                project_id:project,
                ...(jobIds?{job_ids:jobIds}:{}),
                ...(chosen?{machine_id:chosen}:{}),
                confirm_allocate:true,
            });
            for(const item of result.results)showResult(item.job_id,
                item.status==='insufficient_capacity'?'Capacity blocked: '+(item.reason||'No eligible placement.'):'');
            const allocated=result.results.filter(x=>x.status==='claimed').length;
            const blocked=allocationBlocks(result.results);
            feedback('hub-job-allocate-message',allocated+' coordination claims created'+
                (blocked?' · '+blocked:'')+' · No execution.');
            await reload();
        }catch(e){
            for(const id of requestedIds)showResult(id,'Capacity request failed: '+e.message);
            feedback('hub-job-allocate-message',e.message);
        }
    }
    $('hub-job-allocate-all').addEventListener('click',()=>allocateJob());
    $('hub-job-preview').addEventListener('click',async()=>{
        try{
            const r=await fetch('/api/hub/jobs/plan',{cache:'no-store'});
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'Job preview unavailable.');
            const selected=(data.jobs||[]).filter(j=>j.project_id===project||
                roleParents.get(j.project_id)===project);
            feedback('hub-job-plan',selected.map(j=>
                j.configuration_name+': '+
                (j.claimed
                    ?('Hub claim on '+(j.machine_name||j.machine_id)+
                        ' · '+(j.receipt_fresh?'agent receipt fresh':'receipt unverified'))
                    :j.capacity_fits?(j.machine_name+' (hypothetical placement)'):
                        'No capacity fit: '+(j.reason||'No eligible placement'))+
                ' · Waiting for trusted adapter; no execution'
            ).join('\n')||'No pending jobs for this project.');
        }catch(e){feedback('hub-job-plan',e.message);}
    });

    async function loadMonitorBees() {
        try {
            const r=await fetch('/api/hub/bees/control',{cache:'no-store'});
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'Bees control unavailable.');
            const kind=data.experiment_owned?'Experiment-managed':
                data.training_enabled?'Ordinary Bees training':'No training active';
            feedback('hub-monitor-training',kind+
                ' · Run '+(data.run_id||'not yet built')+
                (data.pending_release?' · Release pending':'')+
                (data.operator_operation?.status==='running'
                    ?' · '+data.operator_operation.kind+' in progress':''));
        }catch(err){feedback('hub-monitor-training',err.message);}
    }
    async function loadLiveBeesWorkers() {
        try {
            const r=await fetch('/api/hub/bees/workers',{cache:'no-store'});
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'Bees workers unavailable.');
            $('hub-live-bees-rows').replaceChildren();
            for(const w of data.workers||[]) {
                const tr=document.createElement('tr');
                cell(tr,w.trainer_id);cell(tr,w.role);cell(tr,w.platform);
                cell(tr,w.state);cell(tr,w.envs??'—');
                cell(tr,w.cpu_pct??'—');cell(tr,w.ram_pct??'—');
                cell(tr,w.accepted_s??'—');cell(tr,w.error||'');
                $('hub-live-bees-rows').append(tr);
            }
            feedback('hub-live-bees-note',data.workers?.length
                ?'Live Bees worker reports for run '+(data.run_id||'unknown')
                :'No Bees trainers currently registered.');
        }catch(err){feedback('hub-live-bees-note',err.message);}
    }
    $('hub-live-bees-refresh').addEventListener('click',loadLiveBeesWorkers);
    $('hub-bees-env-args').addEventListener('input',()=>{envArgsTouched=true;});

    async function loadBeesControl(){
        if(project!=='bees'||tab!=='train')return;
        try {
            const r=await fetch('/api/hub/bees/control',{cache:'no-store'});
            const data=await r.json();
            if(!r.ok)throw Error(data.error||'Bees control unavailable.');
            const op=data.operator_operation;
            if(!envArgsTouched) $('hub-bees-env-args').value=
                (data.env_args||[]).join('\n');
            feedback('hub-bees-control-status','Run: '+(data.run_id||'None')+' · '+
                (data.training_enabled?'Training active':'Training stopped')+
                (data.experiment_owned?' · Experiment manager owns this run':''));
            feedback('hub-operator-message',op?op.kind+' · '+op.status+' · '+op.message:'');
            const blocked=data.experiment_owned||data.queue_armed||
                data.pending_release||op?.status==='running';
            $('hub-bees-resume').disabled=blocked||data.training_enabled||
                data.initial_build_required;
            $('hub-bees-new').disabled=blocked||data.training_enabled||
                data.initial_build_required;
            $('hub-bees-build').disabled=blocked||data.training_enabled;
            $('hub-bees-update-workers').disabled=blocked||data.training_enabled||
                !data.run_id;
            $('hub-bees-stop').disabled=blocked||!data.training_enabled;
            $('hub-bees-env-args').disabled=blocked||data.training_enabled;
        }catch(err){feedback('hub-bees-control-status',err.message);}
    }
    async function beesCommand(kind,params,question){
        if(!confirm(question))return;
        try {
            await action('hub/bees/'+kind,params);
            feedback('hub-operator-message','Operation accepted by Bees operator.');
            await loadBeesControl();
        }catch(e){feedback('hub-operator-message',e.message);}
    }
    function currentEnvArgs() {
        return $('hub-bees-env-args').value.split('\n').map(s=>s.trim()).filter(Boolean);
    }
    $('hub-bees-resume').addEventListener('click',()=>beesCommand('start',{
        mode:'resume',env_args:currentEnvArgs(),confirm_environment_change:true,
    },'Start or resume the current Bees run? Changing these environment arguments can affect its scientific comparability; the optimizer lineage will be preserved.'));
    $('hub-bees-new').addEventListener('click',()=>beesCommand('start',{
        mode:'new',confirm_new_run:true,env_args:currentEnvArgs(),
    },'Create a NEW Bees run and optimizer using the entered Unity environment arguments? Previous checkpoints are retained.'));
    $('hub-bees-build').addEventListener('click',()=>beesCommand('build',{confirm_build:true},
        'Compile new Windows and Linux Unity RL builds? Compatibility changes may require a new run.'));
    $('hub-bees-stop').addEventListener('click',()=>beesCommand('stop',{confirm_stop:true},
        'Gracefully stop ordinary Bees training and preserve its checkpoints?'));
    $('hub-bees-update-workers').addEventListener('click',()=>beesCommand(
        'update-workers',{confirm_update:true},
        'Publish updated remote worker software for this stopped Bees run? The worker release and run identity are verified by the existing operator.'));

    selectTab(tab);
    reload();
    setInterval(()=>{
        if(document.visibilityState==='hidden')return;
        // Chart polling remains independent, but slow requests must not
        // accumulate another complete state/catalog fetch every ten seconds.
        if(tab==='compare')loadComparison();
        if(!stateRequests)reload();
        if(tab==='train')loadBeesControl();
        if(tab==='monitor'&&project==='bees')loadMonitorBees();
        if(tab==='machines')loadLiveBeesWorkers();
    },10000);
});
