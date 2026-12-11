'use strict';

// Machine-owned Bees WAN actors participate in Hub CPU/GPU reservations but
// never own PPO updates, the optimizer, policy promotion or checkpoints.
const fs=require('node:fs');
const path=require('node:path');
const crypto=require('node:crypto');
const {spawnSync}=require('node:child_process');
const {validateProgress,MAX_PROGRESS_BYTES}=require('./experiment_hub_progress');
const {GAMEPLAY_METRICS}=require('./experiment_hub_bees_gameplay_metrics');
const {prepare: prepareImmutableRuntime,fileHash}=
    require('./experiment_hub_bees_immutable_runtime');
const {privateKey,brokerPort,identity,MAX_NATIVE_REMOTE_ENVS}=require('./experiment_hub_bees_wan_identity');
const {unityWorkerTreeSha256,pinnedWorkerRelease}=
    require('./experiment_hub_bees_worker_identity');

const UUID=/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
const SHA=/^[0-9a-f]{64}$/;
const TAILNET=/^100\.(?:6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.(?:0|[1-9][0-9]{0,2})\.(?:0|[1-9][0-9]{0,2})$/;
const SSH_USER=/^[a-z_][a-z0-9_-]{0,31}$/;
const PCI=/^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const CUDA_UUID=/^GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const SAFE=/^[a-zA-Z0-9_./:@=+\-, ]+$/;
const safeLocal=value=>process.platform==='win32'
    ?typeof value==='string'&&value.length>0&&value.length<=1024&&
        !/[\x00-\x1f]/.test(value)
    :SAFE.test(String(value||''));

function trustedFile(raw,label,executable=false,preservePath=false) {
    if(typeof raw!=='string'||!path.isAbsolute(raw)||!safeLocal(raw))
        throw Error(label+' must be an approved absolute Linux path.');
    const real=fs.realpathSync(raw);
    if((!preservePath&&real!==raw)||!safeLocal(real))
        throw Error(label+' may not be redirected.');
    const st=fs.statSync(raw);
    if(!st.isFile()||executable&&process.platform!=='win32'&&
        (st.mode&0o111)===0)
        throw Error(label+' is not a usable installed file.');
    // Only the locally configured Python interpreter may retain its venv symlink.
    return preservePath?raw:real;
}
function createBeesRolloutAdapter({
    projectRoot,pythonPath,workerExecutable,artifactRoot,
    keyPath,forwardPort,sshForward=null,releaseManifestPath=null,
    runtimeArchive=null,runtimeSha256=null,runtimeVersion=null,runtimeBuildId=null,
    enableWindowsCuda=false,enableLinuxCuda=false,enableLinuxRocm=true,directForward=null,
}) {
    if(!['linux','win32'].includes(process.platform))
        throw Error('Bees WAN remote actors require Linux or Windows native supervision.');
    if(typeof enableWindowsCuda!=='boolean'||
        enableWindowsCuda&&process.platform!=='win32')
        throw Error('Bees CUDA actors require an explicitly opted-in Windows GPU runtime.');
    if(typeof enableLinuxCuda!=='boolean'||enableLinuxCuda&&(process.platform!=='linux'||enableLinuxRocm))
        throw Error('Linux CUDA requires an exclusive CUDA runtime selection.');
    const enableCuda=enableWindowsCuda||enableLinuxCuda;
    const project=fs.realpathSync(projectRoot);
    const artifacts=fs.realpathSync(artifactRoot);
    if(!safeLocal(project)||!safeLocal(artifacts)||
        !fs.statSync(project).isDirectory()||
        !fs.statSync(artifacts).isDirectory()||
        project===artifacts||artifacts.startsWith(project+path.sep))
        throw Error('Bees remote actor artifacts must use a separate real local directory.');
    const python=trustedFile(pythonPath,'Bees remote Python',true,true);
    const worker=trustedFile(workerExecutable,'Bees Linux Unity worker',true);
    if(path.basename(worker)!==(process.platform==='win32'
        ?'Bees RL Training.exe':'Bees RL Training.x86_64'))
        throw Error('Bees WAN actor requires the dedicated Unity worker for this machine OS.');
    const secret=privateKey(keyPath);
    const tunnelPort=brokerPort(forwardPort);
    const release=releaseManifestPath?
        pinnedWorkerRelease(releaseManifestPath,worker):null;
    // Machine operator owns SSH enrollment; no Hub job can select remote
    // peers, credentials, transport flags, broker ports, or executable.
    let approvedForward=null;
    if(typeof enableLinuxRocm!=='boolean')throw Error('Invalid ROCm capability');
    let approvedDirect=null;
    if(directForward!==null){
        if(sshForward!==null||!directForward||
            !/^[a-z][a-z0-9_-]{0,47}$/.test(String(directForward.learnerMachineId||''))||
            !TAILNET.test(String(directForward.tailnetIp||''))||
            directForward.tailnetIp.split('.').some(x=>Number(x)>255))throw Error('Invalid direct tailnet broker');
        approvedDirect=Object.freeze({learner_machine_id:directForward.learnerMachineId,tailnet_ip:directForward.tailnetIp});
    }
    if(sshForward!==null) {
        if(!sshForward||typeof sshForward!=='object'||Array.isArray(sshForward)||
            Object.keys(sshForward).some(k=>![
                'learnerMachineId','tailnetIp','sshUser','identityFile',
                'knownHostsFile','sshPort','brokerPort','sshExecutable',
            ].includes(k))||
            !/^[a-z][a-z0-9_-]{0,47}$/.test(String(sshForward.learnerMachineId||''))||
            !TAILNET.test(String(sshForward.tailnetIp||''))||
            sshForward.tailnetIp.split('.').some(x=>Number(x)>255)||
            !SSH_USER.test(String(sshForward.sshUser||''))||
            !Number.isSafeInteger(sshForward.sshPort)||
            sshForward.sshPort<1||sshForward.sshPort>65535)
            throw Error('Bees WAN SSH forward must target a pinned Tailnet learner and approved login identity.');
        const ssh=trustedFile(sshForward.sshExecutable||
            (process.platform==='win32'
                ?path.join(process.env.SystemRoot||'C:\\Windows',
                    'System32','OpenSSH','ssh.exe')
                :'/usr/bin/ssh'),
            'System OpenSSH',true);
        const keyFile=trustedFile(sshForward.identityFile,'Private SSH identity');
        const hostFile=trustedFile(sshForward.knownHostsFile,'Pinned SSH known_hosts');
        const privateStat=fs.statSync(keyFile);
        const hostStat=fs.statSync(hostFile);
        if(!fs.statSync(keyFile).isFile()||privateStat.size<16||
            privateStat.size>32768||
            process.platform!=='win32'&&(
                (privateStat.mode&0o077)!==0||
                typeof process.getuid==='function'&&
                    privateStat.uid!==process.getuid())||
            hostStat.size<40||hostStat.size>1048576)
            throw Error('Bees WAN SSH credentials must be local pinned files; private key must be owned and mode 0600.');
        approvedForward=Object.freeze({
            learner_machine_id:sshForward.learnerMachineId,
            tailnet_ip:sshForward.tailnetIp,
            ssh_user:sshForward.sshUser,
            ssh_identity_file:keyFile,
            ssh_known_hosts_file:hostFile,
            ssh_port:sshForward.sshPort,
            remote_broker_port:brokerPort(sshForward.brokerPort),
            ssh_executable:ssh,
        });
    }
    const pinned=prepareImmutableRuntime({
        project,python,artifactRoot:artifacts,workerSha:fileHash(worker),
        runtimeArchive,runtimeSha256,runtimeVersion,runtimeBuildId,
    });
    const source=name=>trustedFile(path.join(pinned.root,name),'Frozen Bees '+name);
    const payload=release?.worker_payload_sha256??unityWorkerTreeSha256(worker);
    const approved={
        worker_payload_sha256:payload,
        wan_release_sha256:release?.release_sha256??payload,
        worker_sha256:fileHash(worker),
        trainer_sha256:fileHash(source('rl_1v1_config.yaml')),
        runtime_version:pinned.runtimeVersion,
        wan_key_fingerprint:secret.fingerprint,
        actor_sha256:fileHash(source('bees_elastic_wan_actor_worker.py')),
        runner_sha256:fileHash(source('experiment_hub_bees_rollout_train.py')),
    };
    const py=spawnSync(python,['-B','-c',
        'import sys,mlagents,torch,yaml,tensorboard;'+
        (fs.readFileSync(source('experiment_hub_bees_native_train.py'),'utf8').includes('HISTORICAL_CHECKPOINT_POOL = True')?'import onnxruntime;':'')+
        'assert sys.version_info[:2]==(3,10);'+
        'assert __import__("importlib.metadata",fromlist=["version"]).version("mlagents")=="1.1.0"'],{
        cwd:project,encoding:'utf8',timeout:20000,maxBuffer:16384,
    });
    if(py.error||py.status!==0)
        throw Error('Bees remote Python probe failed: '+
            String(py.error?.message||py.stderr||py.stdout||py.status).trim().slice(-1600));
    if(enableCuda) {
        const gpu=spawnSync(python,['-B','-c',
            'import torch; assert torch.version.cuda and torch.cuda.is_available()'],{
            cwd:project,encoding:'utf8',windowsHide:true,timeout:20000,maxBuffer:16384,
        });
        if(gpu.error||gpu.status!==0)
            throw Error('Bees CUDA actor needs a functioning installed PyTorch CUDA backend.');
    }
    const runtime=Object.freeze({
        training:source('bees_mlagents_learn.py'),
        trainer:source('rl_1v1_config.yaml'),
        evaluator:source('bees_experiment_benchmark.py'),
        evaluatorCore:source('bees_continual_evaluate.py'),
        opponents:source('bees_experiment_scripted.py'),
        actor:source('bees_elastic_wan_actor_worker.py'),
        runner:source('experiment_hub_bees_rollout_train.py'),
    });
    if(enableLinuxCuda&&!fs.readFileSync(runtime.runner,'utf8').includes('experiment_hub_bees_cuda_verify'))
        throw Error('Rebuild the Bees runtime with Linux CUDA support.');
    if(approvedDirect&&!fs.readFileSync(runtime.runner,'utf8').includes('tailnet_host'))
        throw Error('Rebuild the Bees learner/worker release with direct tailnet support.');
    return {
        executable:python,cwd:project,stop_policy:'terminate-group',
        ...(enableCuda?{gpu_execution:'cuda'}:{}),
        ...(enableLinuxCuda?{linux_cuda_execution:true}:{}),
        design_catalog:{bees_rollout:{
            version:1,fields:[],
            ...(fs.readFileSync(runtime.runner,'utf8').includes('from bees_hub_episode_metrics import EpisodeMetrics')&&
                fs.existsSync(path.join(path.dirname(runtime.runner),'bees_hub_episode_metrics.py'))&&
                fs.readFileSync(path.join(path.dirname(runtime.runner),'bees_hub_episode_metrics.py'),'utf8').includes('bees_raw_epoch')?
                {metric_catalog:{base:[...GAMEPLAY_METRICS,
                    'actor_consumed_steps','actor_consumed_steps_per_second',
                    'actor_accepted_steps','actor_accepted_steps_per_second',
                    'actor_process_count','actor_active_environments','actor_target_environments',
                    'actor_arenas_per_process','actor_active_arenas',
                    'actor_adaptive_memory_bytes','actor_effective_cpu_capacity',
                    'actor_process_trial_active','actor_inference_threads','actor_active_upload_workers',
                    'actor_inference_gather_microseconds','actor_prefetched_policy_activations',
                    'actor_raw_upload_requests','actor_compressed_upload_requests',
                    'actor_upload_serialized_bytes','actor_upload_wire_bytes',
                    'actor_upload_admission_checks','actor_upload_admission_deferrals',
                    'actor_local_discovery_steps_per_second',
                    ...['processes','environments','arenas_per_process','seconds',
                        'accepted_steps_per_second','consumed_steps_per_second','peak_memory_bytes']
                        .map(field=>'actor_capacity_sample_'+field)]}}:{}),
            worker_sha256:approved.worker_sha256,
            worker_payload_sha256:approved.worker_payload_sha256,
            wan_release_sha256:approved.wan_release_sha256,
            trainer_sha256:approved.trainer_sha256,
            runtime_version:approved.runtime_version,
            wan_key_fingerprint:approved.wan_key_fingerprint,
            wan_forward_managed:Boolean(approvedForward||approvedDirect),
            ...(approvedDirect?{wan_direct_host:approvedDirect.tailnet_ip,wan_direct_port:tunnelPort}:{}),
            cuda_enabled:enableCuda,
            ...((approvedForward||approvedDirect)?{
                wan_target_machine_id:(approvedForward||approvedDirect).learner_machine_id,
            }:{}),
        }},
        bees_rollout_versions:{...approved},
        ...(process.platform==='linux'&&(enableLinuxRocm||enableLinuxCuda)?{gpu_verify_args(parameters,context) {
            if(process.platform!=='linux'||parameters?.device!=='cuda'||
                !PCI.test(String(context?.gpu_pci_address||'')))
                throw Error('Bees remote actor requires one exclusive physical GPU lease.');
            if(enableLinuxCuda) {
                if(!CUDA_UUID.test(String(context.gpu_cuda_uuid||'')))throw Error('Missing leased CUDA UUID.');
                return ['-B',path.join(__dirname,'experiment_hub_bees_cuda_verify.py'),
                    context.gpu_pci_address,context.gpu_cuda_uuid];
            }
            return ['-B',path.join(__dirname,'experiment_hub_tinybrains_rocm_verify.py'),
                context.gpu_pci_address];
        }}:{}),
        args(parameters,context) {
            if(!parameters||typeof parameters!=='object'||Array.isArray(parameters)||
                Object.keys(parameters).some(key=>![
                    'learner_job_id','lineage_root_id','worker_sha256',
                    'trainer_sha256','runtime_version','wan_key_fingerprint',
                    'worker_payload_sha256','wan_release_sha256','envs','device','slot','auto_envs','actor_processes',
                ].includes(key))||
                (parameters.auto_envs!==undefined&&typeof parameters.auto_envs!=='boolean')||
                (parameters.auto_envs===true&&(!Number.isSafeInteger(context.ram_quota_mb)||
                    context.ram_quota_mb<1))||
                !UUID.test(String(parameters.learner_job_id||''))||
                !UUID.test(String(parameters.lineage_root_id||''))||
                parameters.learner_job_id===context.job_id||
                !Number.isSafeInteger(parameters.slot)||
                parameters.slot<0||parameters.slot>63||
                !UUID.test(String(context.job_id||''))||
                context.project_id!=='bees_rollout'||
                !Number.isSafeInteger(parameters.envs)||parameters.envs<1||
                parameters.envs>MAX_NATIVE_REMOTE_ENVS||
                !Number.isSafeInteger(parameters.actor_processes??1)||(parameters.actor_processes??1)<1||
                (parameters.actor_processes??1)>Math.min(8,parameters.envs)||
                !Number.isSafeInteger(context.cpu_quota)||context.cpu_quota<1||
                parameters.envs>context.cpu_quota||
                !['cpu','cuda'].includes(parameters.device)||
                (parameters.device==='cuda'
                    ?!PCI.test(String(context.gpu_pci_address||''))||
                        context.gpu_mode!=='exclusive'||
                        context.gpu_pci_addresses!==undefined||
                        (enableCuda
                            ?!CUDA_UUID.test(String(context.gpu_cuda_uuid||''))
                            :process.platform!=='linux'||!enableLinuxRocm||context.gpu_cuda_uuid!==undefined)
                    :context.gpu_pci_address!==undefined||
                        context.gpu_cuda_uuid!==undefined||
                        context.gpu_pci_addresses!==undefined))
                throw Error('Bees WAN rollout requires one frozen learner, exact CPU or exclusive GPU lease, and a valid local environment population.');
            for(const key of ['worker_sha256','worker_payload_sha256',
                'wan_release_sha256','trainer_sha256','runtime_version',
                'wan_key_fingerprint'])
                if(parameters[key]!==approved[key])
                    throw Error('Bees remote rollout source or private session key does not match its approved learner.');
            const checkedRelease=release?
                pinnedWorkerRelease(releaseManifestPath,worker):null;
            if(privateKey(secret.path).fingerprint!==secret.fingerprint||
                fileHash(worker)!==approved.worker_sha256||
                (checkedRelease?.worker_payload_sha256??unityWorkerTreeSha256(worker))!==
                    approved.worker_payload_sha256||
                fileHash(runtime.trainer)!==approved.trainer_sha256||
                fileHash(runtime.actor)!==approved.actor_sha256||
                fileHash(runtime.runner)!==approved.runner_sha256||
                checkedRelease&&checkedRelease.release_sha256!==
                    approved.wan_release_sha256)
                throw Error('The approved Bees WAN actor installation changed after enrollment.');
            // This identity must equal the learner's, not the actor's Hub
            // lineage ID. Both sides use only SHA-pinned source identities.
            identity(approved.wan_release_sha256,approved.trainer_sha256,
                approved.runtime_version,parameters.lineage_root_id);
            const root=path.join(artifacts,context.job_id);
            fs.mkdirSync(root,{mode:0o700});
            if(fs.realpathSync(root)!==root||
                process.platform!=='win32'&&(fs.statSync(root).mode&0o077))
                throw Error('Bees remote job artifact owner must be private and unredirected.');
            const job={
                schema_version:approvedDirect?3:approvedForward?2:1,job_id:context.job_id,
                learner_job_id:parameters.learner_job_id,
                lineage_root_id:parameters.lineage_root_id,
                slot:parameters.slot,
                output_root:root,
                game_binary:worker,game_sha256:approved.worker_sha256,
                game_payload_sha256:approved.worker_payload_sha256,
                wan_release_sha256:approved.wan_release_sha256,
                training_script:runtime.training,
                training_sha256:fileHash(runtime.training),
                trainer_source:runtime.trainer,
                trainer_sha256:approved.trainer_sha256,
                runtime_version:approved.runtime_version,
                evaluator_script:runtime.evaluator,
                evaluator_core:runtime.evaluatorCore,
                opponent_script:runtime.opponents,
                actor_script:runtime.actor,actor_sha256:approved.actor_sha256,
                envs:parameters.envs,actor_processes:parameters.actor_processes??1,
                ...(parameters.auto_envs===true?{auto_envs:true,
                    cpu_quota:context.cpu_quota,ram_quota_mb:context.ram_quota_mb}:{}),
                // GPU rollout uses a single inference owner; CPU rollout shares
                // the lease with the Unity simulation population.
                torch_threads:parameters.device==='cuda'?1:
                    Math.max(1,Math.min(64,Math.floor(parameters.envs/(parameters.actor_processes??1)),
                        Math.floor(context.cpu_quota/(2*(parameters.actor_processes??1))))),
                device:parameters.device,
                expected_gpu_pci:context.gpu_pci_address??null,
                expected_gpu_cuda_uuid:context.gpu_cuda_uuid??null,
                auth_token_file:secret.path,
                auth_token_fingerprint:secret.fingerprint,
                broker_port:tunnelPort,
                ...(approvedForward?{ssh_forward:approvedForward}:{}),
                ...(approvedDirect?{tailnet_host:approvedDirect.tailnet_ip}:{}),
            };
            const frozen=path.join(root,'job.json');
            fs.writeFileSync(frozen,JSON.stringify(job,null,2)+'\n',{
                flag:'wx',mode:0o600,
            });
            return ['-B',runtime.runner,'--job',frozen];
        },
        readProgress(context) {
            if(context?.project_id!=='bees_rollout'||!UUID.test(String(context.job_id||'')))
                throw Error('Invalid Bees remote progress identity.');
            const filename=path.join(artifacts,context.job_id,'progress.json');
            if(!fs.existsSync(filename))return null;
            if(fs.realpathSync(filename)!==filename)
                throw Error('Bees remote progress path is redirected.');
            const fd=fs.openSync(filename,'r');
            try {
                const stat=fs.fstatSync(fd);
                if(!stat.isFile()||stat.size<1||stat.size>MAX_PROGRESS_BYTES)
                    throw Error('Invalid Bees remote progress size.');
                const bytes=Buffer.alloc(stat.size);
                if(fs.readSync(fd,bytes,0,bytes.length,0)!==bytes.length)
                    throw Error('Bees remote progress changed during reading.');
                const value=validateProgress(JSON.parse(bytes.toString('utf8')),'bees_rollout');
                if(value.experiment_id!==context.job_id||value.segment_id!=='simulation')
                    throw Error('Bees remote progress identity changed.');
                return value;
            }finally {fs.closeSync(fd);}
        },
        artifact_export_dir(jobId) {
            if(!UUID.test(String(jobId||'')))throw Error('Invalid Bees remote job ID.');
            return path.join(artifacts,jobId);
        },
    };
}
module.exports={createBeesRolloutAdapter};
