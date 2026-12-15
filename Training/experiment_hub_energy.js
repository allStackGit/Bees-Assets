'use strict';

// Observational accounting for physical CPU packages and exclusively bound GPUs.
// No power estimate from utilization, no extrapolation across absent samples,
// and no claim of process-level or wall-outlet attribution.
const MAX_INTERVAL_MS=45000;
const finite=n=>typeof n==='number'&&Number.isFinite(n)&&n>=0;
const sum=(values)=>values.reduce((a,b)=>a+b,0);
const measuredSum=values=>{
    const measured=values.filter(finite);
    return measured.length?sum(measured):null;
};
function normalizeCpuPackages(value) {
    if(!Array.isArray(value)||value.length>32)return [];
    const ids=new Set(),result=[];
    for(const row of value) {
        if(!row||! /^(?:powercap-package|amd-energy-socket)-[0-9]{1,3}$/.test(row.id)||
            ids.has(row.id)||!Number.isSafeInteger(row.energy_uj)||row.energy_uj<0||
            (row.max_energy_range_uj!=null&&(!Number.isSafeInteger(row.max_energy_range_uj)||
                row.max_energy_range_uj<=0||row.energy_uj>row.max_energy_range_uj)))return [];
        ids.add(row.id);
        result.push({id:row.id,energy_uj:row.energy_uj,
            max_energy_range_uj:row.max_energy_range_uj??null});
    }
    return result.sort((a,b)=>a.id.localeCompare(b.id));
}
function cpuIntervalWh(before,after,seconds) {
    if(!before?.length||before.length!==after?.length)return null;
    let microjoules=0;
    for(let i=0;i<before.length;i++) {
        const a=before[i],b=after[i],range=a.max_energy_range_uj;
        if(a.id!==b.id||range!==b.max_energy_range_uj)return null;
        // Do not infer multiple wraps or a reset. A generous per-socket
        // physical bound rejects discontinuities, including implausible wraps.
        const bound=seconds*2000*1e6;
        if(range!==null&&range<=bound)return null;
        let delta=b.energy_uj-a.energy_uj;
        if(delta<0&&range!==null)delta+=range;
        if(delta<0||delta>bound)return null;
        microjoules+=delta;
    }
    return microjoules/3.6e9;
}
function validStage(n) {
    return Number.isSafeInteger(n)&&n>=0&&n<4096?n:null;
}
function initialState(job) {
    return {version:1,job_id:job.id,last:null,first_at:null,devices:{},
        stage_wh:{},unassigned_stage_wh:0,unobserved_seconds:0,
        first_step:null,last_step:null,steps_valid:true,peak_w:null,group_peak_w:null};
}
function advanceEnergy(previous,job,sample) {
    if(!sample)return previous;
    const state=previous?JSON.parse(JSON.stringify(previous)):initialState(job);
    const last=state.last;
    if(last&&sample.at<=last.at)return previous;
    const gpuRows=sample.gpus||[];
    const same=last&&last.dispatch===sample.dispatch&&last.machine===sample.machine;
    const dt=same?(sample.at-last.at)/1000:0;
    const continuous=same&&sample.previousAt===last.at&&dt>=1&&dt<=MAX_INTERVAL_MS/1000;
    const stage=validStage(sample.stage);
    const stageMatched=continuous&&stage!==null&&last.stage===stage;
    if(same&&!continuous)state.unobserved_seconds+=dt;
    const readings=[{id:sample.machine+'|cpu',kind:'cpu',
        wh:continuous?cpuIntervalWh(last.cpu,sample.cpu,dt):null,
        watts:null}];
    for(const gpu of gpuRows) {
        const prior=continuous?last.gpus.find(g=>g.pci===gpu.pci):null;
        readings.push({id:sample.machine+'|gpu|'+gpu.pci,kind:'gpu',
            pci:gpu.pci,watts:gpu.watts,
            wh:prior&&finite(prior.watts)&&finite(gpu.watts)
                ?(prior.watts+gpu.watts)*dt/7200:null});
    }
    let intervalWh=0,anyMeasured=false;
    const powers=[];
    for(const row of readings) {
        const device=state.devices[row.id]||(state.devices[row.id]={
            machine_id:sample.machine,kind:row.kind,pci_address:row.pci??null,
            wh:null,observed_seconds:0,expected_seconds:0});
        if(continuous)device.expected_seconds+=dt;
        if(finite(row.wh)) {
            device.wh=(device.wh??0)+row.wh;
            device.observed_seconds+=dt;
            intervalWh+=row.wh;
            anyMeasured=true;
        }
        const watts=row.kind==='cpu'&&finite(row.wh)?row.wh*3600/dt:row.watts;
        if(finite(watts))powers.push(watts);
    }
    if(anyMeasured) {
        if(stageMatched)state.stage_wh[stage]=(state.stage_wh[stage]??0)+intervalWh;
        else state.unassigned_stage_wh+=intervalWh;
    }
    const currentW=measuredSum(powers);
    if(currentW!==null)state.peak_w=Math.max(state.peak_w??0,currentW);
    if(Number.isSafeInteger(sample.step)&&sample.step>=0) {
        if(state.first_step===null)state.first_step=sample.step;
        if(state.last_step!==null&&sample.step<state.last_step)state.steps_valid=false;
        state.last_step=sample.step;
    }
    state.first_at??=sample.at;
    state.last={at:sample.at,dispatch:sample.dispatch,machine:sample.machine,
        stage,cpu:sample.cpu,gpus:gpuRows,power_w:currentW};
    return state;
}
function validEnergyState(state,job) {
    if(!state||state.version!==1||state.job_id!==job.id||
        !Number.isSafeInteger(state.first_at)||!Number.isSafeInteger(state.last?.at)||
        state.first_at<0||state.last.at>8640000000000000||
        state.first_at>state.last.at||!Array.isArray(state.last.cpu)||
        !Array.isArray(state.last.gpus)||!state.devices||!state.stage_wh||
        typeof state.devices!=='object'||typeof state.stage_wh!=='object'||
        !finite(state.unobserved_seconds)||!finite(state.unassigned_stage_wh))return false;
    return Object.values(state.devices).every(d=>d&&
        typeof d.machine_id==='string'&&['cpu','gpu'].includes(d.kind)&&
        (d.wh===null||finite(d.wh))&&finite(d.expected_seconds)&&
        finite(d.observed_seconds)&&d.observed_seconds<=d.expected_seconds)&&
        Object.entries(state.stage_wh).every(([k,v])=>validStage(Number(k))!==null&&finite(v));
}
function summarizeDevices(devices) {
    const cpu=devices.filter(d=>d.kind==='cpu'),gpu=devices.filter(d=>d.kind==='gpu');
    const expected=sum(devices.map(d=>d.expected_seconds));
    return {measured_wh:measuredSum(devices.map(d=>d.wh)),
        cpu_wh:measuredSum(cpu.map(d=>d.wh)),gpu_wh:measuredSum(gpu.map(d=>d.wh)),
        expected_component_seconds:expected,
        measured_component_seconds:sum(devices.map(d=>d.observed_seconds)),
        coverage_pct:expected?100*sum(devices.map(d=>d.observed_seconds))/expected:null};
}
function membersOf(job,jobs) {
    return [job,...(job.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0
        ?jobs.filter(j=>j.project_id==='bees_rollout'&&j.frozen_parameters?.learner_job_id===job.id)
        :[])];
}
function groupEnergy(job,jobs,stateFor) {
    const members=membersOf(job,jobs);
    const records=members.map(j=>({job:j,state:stateFor(j)})).filter(x=>x.state?.last);
    if(!records.length)return null;
    const own=records.find(x=>x.job.id===job.id)?.state;
    const devices=records.flatMap(x=>Object.values(x.state.devices));
    const total=summarizeDevices(devices);
    const first=Math.min(...records.map(x=>x.state.first_at));
    const last=Math.max(...records.map(x=>x.state.last.at));
    const wallSeconds=(last-first)/1000;
    const byMachine=new Map();
    for(const device of devices) {
        if(!byMachine.has(device.machine_id))byMachine.set(device.machine_id,new Map());
        const map=byMachine.get(device.machine_id);
        const key=device.kind+'|'+(device.pci_address||'');
        const old=map.get(key);
        map.set(key,old?{...old,wh:measuredSum([old.wh,device.wh]),
            observed_seconds:old.observed_seconds+device.observed_seconds,
            expected_seconds:old.expected_seconds+device.expected_seconds}:device);
    }
    const machines=[...byMachine].map(([machine_id,map])=>{
        const list=[...map.values()];
        return {machine_id,...summarizeDevices(list),
            gpu_devices:list.filter(d=>d.kind==='gpu').map(d=>({pci_address:d.pci_address,
                measured_wh:d.wh,coverage_pct:d.expected_seconds
                    ?100*d.observed_seconds/d.expected_seconds:null}))};
    });
    const stageTotals=new Map();
    for(const {state} of records)for(const [stage,wh] of Object.entries(state.stage_wh))
        stageTotals.set(Number(stage),(stageTotals.get(Number(stage))??0)+wh);
    // Agents report asynchronously. Only recent live physical samples are
    // eligible for the approximate simultaneous group power observation.
    const currentW=measuredSum(records.filter(({job:j,state})=>
        ['running','stop_requested'].includes(j.status)&&last-state.last.at<=MAX_INTERVAL_MS)
        .map(({state})=>state.last.power_w));
    const stepDelta=job.project_id==='bees_native'&&own?.steps_valid&&
        own.first_step!==null&&own.last_step>=own.first_step?own.last_step-own.first_step:null;
    return {...total,first_observed_at:new Date(first).toISOString(),
        last_observed_at:new Date(last).toISOString(),
        observed_wall_seconds:wallSeconds,
        average_measured_power_w:total.measured_wh!==null&&wallSeconds>0
            ?total.measured_wh*3600/wallSeconds:null,
        peak_measured_power_w:own?.group_peak_w??own?.peak_w??null,
        current_measured_power_w:currentW,
        unobserved_machine_seconds:sum(records.map(x=>x.state.unobserved_seconds)),
        machines,missing_member_count:members.filter(j=>j.dispatch_id&&!records.some(x=>x.job.id===j.id)).length,
        stages:[...stageTotals].sort((a,b)=>a[0]-b[0]).map(([stage,measured_wh])=>({stage,measured_wh})),
        current_stage:own?.last.stage??null,
        unassigned_stage_wh:sum(records.map(x=>x.state.unassigned_stage_wh)),
        observed_steps:stepDelta,
        steps_per_wh:stepDelta>0&&total.measured_wh>0?stepDelta/total.measured_wh:null,
        kwh_per_billion_steps:stepDelta>0&&total.measured_wh!==null
            ?total.measured_wh*1e6/stepDelta:null};
}
function energySummary(job,jobs,stateFor) {
    const summary=groupEnergy(job,jobs,stateFor);
    if(!summary)return null;
    const visited=new Set([job.id]);
    const lineage=[summary.measured_wh];
    let parent=job.continuation_of_job_id;
    while(parent&&!visited.has(parent)) {
        visited.add(parent);
        const ancestor=jobs.find(j=>j.id===parent);
        if(!ancestor||ancestor.project_id!==job.project_id)break;
        lineage.push(groupEnergy(ancestor,jobs,stateFor)?.measured_wh??null);
        parent=ancestor.continuation_of_job_id;
    }
    return {...summary,lineage_measured_wh:measuredSum(lineage)};
}
function energyMetrics(summary,own) {
    if(!summary)return {};
    const result={};
    const add=(name,value,unit)=>{
        if(finite(value)&&value<=1e12)result[name]={value,unit};
    };
    const local=own?summarizeDevices(Object.values(own.devices)):null;
    add('host_cpu_energy_wh',local?.cpu_wh,'wh');
    add('host_gpu_energy_wh',local?.gpu_wh,'wh');
    add('host_measured_energy_wh',local?.measured_wh,'wh');
    add('host_energy_coverage_pct',local?.coverage_pct,'scalar');
    add('run_measured_energy_wh',summary.measured_wh,'wh');
    add('run_measured_energy_kwh',summary.measured_wh===null?null:summary.measured_wh/1000,'kwh');
    add('run_cpu_energy_wh',summary.cpu_wh,'wh');
    add('run_gpu_energy_wh',summary.gpu_wh,'wh');
    add('run_average_measured_power_w',summary.average_measured_power_w,'watts');
    add('run_peak_measured_power_w',summary.peak_measured_power_w,'watts');
    add('run_steps_per_wh',summary.steps_per_wh,'steps_per_wh');
    add('run_kwh_per_billion_steps',summary.kwh_per_billion_steps,'kwh_per_billion_steps');
    add('run_energy_coverage_pct',summary.coverage_pct,'scalar');
    add('run_energy_unobserved_machine_seconds',summary.unobserved_machine_seconds,'seconds');
    add('run_current_stage_energy_wh',summary.stages.find(s=>s.stage===summary.current_stage)?.measured_wh,'wh');
    add('run_unassigned_stage_energy_wh',summary.measured_wh===null?null:summary.unassigned_stage_wh,'wh');
    add('lineage_measured_energy_wh',summary.lineage_measured_wh,'wh');
    return result;
}
module.exports={normalizeCpuPackages,advanceEnergy,validEnergyState,energySummary,energyMetrics};
