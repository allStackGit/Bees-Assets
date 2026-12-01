'use strict';

// Fixed local systemd launcher. The caller holds a host-wide flock for the
// entire invocation, including CPU fallback and any GPU lease cleanup.
const fs=require('node:fs');
const path=require('node:path');
const {spawn,spawnSync}=require('node:child_process');
const image='tinybrains-rocm:halifax-evaluator';
const docker=['/usr/bin/docker'];
const pciPattern=/^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const [cpuLauncher,...args]=process.argv.slice(2);
const option=key=>args[args.indexOf(key)+1];
const machine=option('--machine');
if(!/^[a-z][a-z0-9_-]{0,47}$/.test(machine||'')||
    option('--port')!=='7148'||option('--hub-host')!=='127.0.0.1'||
    args[0]!=='-B'||args[1]!==path.join(__dirname,'experiment_hub_tinybrains_eval_poll.py'))
    throw Error('GPU evaluator launcher requires the approved local poller.');
const name='bees-hub-tinybrains-evaluator-'+machine;
const home=process.env.HOME;
const project=path.join(home,'ai/projects/tinybrains/Ants-MAPOCA');
const hubRoot=path.dirname(__dirname);
const cache=path.join(home,'ai/experiments/tinybrains-cache');
const suiteRoot=path.join(home,'evaluation-audits/tinybrains/suites');
const scratch=option('--scratch'),receipts=option('--receipt-root'),artifacts=option('--artifact-root');
const engine=option('--engine-path');

function inspect(command) {
    const result=spawnSync('/usr/bin/sudo',['-n',...docker,...command],
        {encoding:'utf8',timeout:10000,maxBuffer:32768});
    if(result.error||result.status!==0)throw Error('Docker inspection unavailable: '+command[0]);
    return result.stdout.trim();
}
function containerAbsent() {
    return inspect(['ps','-aq','--filter','name=^/'+name+'$'])==='';
}
async function api(route,body) {
    const response=await fetch('http://127.0.0.1:7148'+route,{
        ...(body?{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)}:{}),
        signal:AbortSignal.timeout(10000)});
    if(!response.ok)throw Error('Local Hub GPU evaluation API: HTTP '+response.status);
    return response.json();
}
const leaseApi='/api/hub/evaluation/local-gpu-lease';
function run(executable,argv,env=process.env) {
    return new Promise((resolve,reject)=>{
        const child=spawn(executable,argv,{stdio:'inherit',env});
        const stop=signal=>child.kill(signal);
        const term=()=>stop('SIGTERM'),interrupt=()=>stop('SIGINT');
        process.once('SIGTERM',term);process.once('SIGINT',interrupt);
        const clear=()=>{process.removeListener('SIGTERM',term);process.removeListener('SIGINT',interrupt);};
        child.once('error',error=>{clear();reject(error);});
        child.once('exit',(code,signal)=>{clear();resolve(code??(signal?1:0));});
    });
}
function cpu() {
    return run(cpuLauncher,args,{...process.env,EXPERIMENT_HUB_CPU_EVALUATOR:'1'});
}
function deviceFor(pci) {
    if(!pciPattern.test(pci||''))throw Error('Invalid evaluator lease GPU PCI identity.');
    const found=fs.readdirSync('/sys/class/drm').filter(node=>/^renderD[0-9]+$/.test(node))
        .filter(node=>path.basename(fs.realpathSync('/sys/class/drm/'+node+'/device')).toLowerCase()===pci);
    if(found.length!==1||fs.readFileSync('/sys/class/drm/'+found[0]+'/device/vendor','utf8').trim()!=='0x1002')
        throw Error('Leased evaluator GPU is not one locally verified AMD render device.');
    return '/dev/dri/'+found[0];
}
async function main() {
    let gpuImage=null;
    try {gpuImage=inspect(['image','inspect','--format={{.Id}}',image]);}
    catch { /* CPU remains available when the evaluator image is missing. */ }
    // Never release or reuse capacity while an earlier Docker container
    // might still be alive after an interrupted launcher process.
    if(!containerAbsent())throw Error('Previous GPU evaluator container still exists; preserving its lease.');
    const state=await api('/api/hub/state');
    const prior=state.reservations.find(row=>row.machine_id===machine&&
        row.evaluator_owner==='tinybrains-local'&&['offered','acknowledged'].includes(row.status));
    if(prior)await api(leaseApi,{machine_id:machine,action:'release',lease_id:prior.id});
    const suites=args.flatMap((arg,i)=>arg==='--suite'?[args[i+1]]:[]);
    const ids=suites.map(suite=>JSON.parse(fs.readFileSync(suite,'utf8')).suite_id);
    const expected=[...ids].sort().join(',');
    const query=new URLSearchParams({project_id:'tinybrains',machine_id:machine,suite_id:ids[0]});
    const response=await api('/api/hub/evaluation/targets?'+query);
    const eligible=response.targets.filter(job=>
        [...(job.required_suite_ids||[ids[0]])].sort().join(',')===expected);
    // Do not start a Docker container merely to discover there is no job
    // for this suite (or that the job needs a different paired scheduler).
    if(!eligible.length) {
        console.log('TinyBrains evaluator idle: no eligible jobs for this suite set.');
        return 0;
    }
    if(!/^sha256:[a-f0-9]{64}$/.test(gpuImage||'')||
        !eligible.some(job=>job.gpu_strength_allowed===true))return cpu();
    const lease=await api(leaseApi,{machine_id:machine,action:'acquire'});
    if(lease.unavailable)return cpu();
    let code;
    try {
        const pci=lease.gpu_bindings?.[0]?.pci_address;
        if(lease.resources?.gpu_count!==1||lease.machine_id!==machine)
            throw Error('Invalid local GPU evaluator reservation.');
        const node=deviceFor(pci);
        const flags=['run','--rm','--name',name,'--label','bees.hub.evaluator.lease='+lease.id,
            '--pull=never','--network=host','--read-only','--cap-drop=ALL',
            '--security-opt=no-new-privileges','--tmpfs=/tmp:rw,nosuid,nodev,size=1g',
            '--cpus=2','--memory=8g','--memory-swap=8g','--user='+process.getuid()+':'+process.getgid(),
            '--device=/dev/kfd:/dev/kfd:rwm','--device='+node+':'+node+':rwm'];
        for(const gid of new Set(['/dev/kfd',node].map(file=>fs.statSync(file).gid)))
            flags.push('--group-add='+gid);
        for(const [dir,mode] of [[project,'ro'],[hubRoot,'ro'],[artifacts,'ro'],[cache,'rw'],
            [suiteRoot,'ro'],[scratch,'rw'],[receipts,'rw']])
            flags.push('-v',dir+':'+dir+':'+mode);
        const env={HOME:'/tmp',PYTHONDONTWRITEBYTECODE:'1',TINYBRAINS_SOURCE_ROOT:'B:/TinyBrains/Ants-MAPOCA',
            TINYBRAINS_HOME:cache,TINYBRAINS_REGISTRY:project+'/games.toml',TINYBRAINS:engine,
            PYTHONPATH:project+'/src:'+project+'/upstream/ants/baselines/src:'+__dirname};
        for(const [key,value] of Object.entries(env))flags.push('-e',key+'='+value);
        console.log('TinyBrains evaluator reserved GPU '+pci+' ('+lease.id+').');
        code=await run('/usr/bin/sudo',['-n',...docker,...flags,'-w',__dirname,
            '--entrypoint','/opt/tinybrains-venv/bin/python',gpuImage,...args,'--gpu-pci',pci]);
    }finally {
        if(containerAbsent())await api(leaseApi,{machine_id:machine,action:'release',lease_id:lease.id});
        else throw Error('GPU evaluator container remains present; retaining its capacity reservation.');
    }
    return code;
}
main().then(code=>{process.exitCode=code;}).catch(error=>{
    console.error('Scheduled TinyBrains evaluation failed: '+error.message);
    process.exitCode=1;
});
