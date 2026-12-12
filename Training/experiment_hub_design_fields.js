'use strict';

// Trusted adapters expose only scalar configuration controls from their actual
// installed config. No browser-supplied path, key, or executable is trusted.
const {isTailnetIPv4,brokerPort}=require('./experiment_hub_bees_wan_identity');
const BAD_KEYS=new Set(['__proto__','prototype','constructor']);
const TRAINING=/^(?:model_config\.)?(?:training|optimizer|ppo|trainer|learning|self_play)(?:\.|$)/i;
function fieldsFor(config,project) {
    const base=project==='tinybrains' ? config?.model_config : config;
    if(!base||typeof base!=='object'||Array.isArray(base))return [];
    const fields=[];
    const visit=(node,segments)=>{
        if(fields.length>128||segments.length>7)return;
        for(const [key,value] of Object.entries(node)) {
            if(!/^[a-z][a-z0-9_]{0,63}$/i.test(key)||BAD_KEYS.has(key))continue;
            const path=segments.concat(key),joined=path.join('.');
            if(value&&typeof value==='object'&&!Array.isArray(value)) {
                if(path.length<7)visit(value,path);
                continue;
            }
            // Persistent PPO fixes rollout counts, action target and episode
            // retention from its resource/job profile; some source-config
            // fields are intentionally not consulted by that runtime.
            if(project==='tinybrains'&&new Set([
                'training.buffer_size','training.batch_size',
                'training.baseline_coefficient','training.complete_episodes',
                'environment.waves','environment.matches_per_wave',
                'environment.map_cycle_start','environment.map_selection',
            ]).has(joined))continue;
            const enums=project==='tinybrains'?{
                'training.action_reduction':['mean','sum'],
            }:project==='courier'?{
                'destination_pattern':['uniform','corners','left','right'],
            }:{};
            const options=enums[joined];
            if(options&&typeof value==='string'&&options.includes(value)) {
                fields.push({key:joined,section:path[0]==='training'?'training':'environment',
                    label:key.replace(/_/g,' ').replace(/\b\w/g,c=>c.toUpperCase()),
                    type:'enum',default:value,options});
                continue;
            }
            if(typeof value!=='number'&&typeof value!=='boolean')continue;
            if(typeof value==='number'&&!Number.isFinite(value))continue;
            // Trainer identities, seed references and runtime device selection
            // are controlled by the approved adapter/profile, not this editor.
            if(/(^|\.)(device|seed|update|updates|worker|workers|threads|checkpoint|version|id|port|path|hash|sha256)(_|\.|$)/i.test(joined)&&
                !(project==='tinybrains'&&joined==='training.checkpoint_every'))
                continue;
            if(project==='tinybrains'&&!['training','environment','reward','self_play'].includes(path[0]))
                continue;
            // JSON cannot preserve 1.0 versus 1. Distinguish semantically
            // fractional model/reward rates from whole-number quantities.
            const leaf=key.toLowerCase();
            const fractional=project==='tinybrains'&&path[0]==='reward'||
                /(?:rate|gamma|lambda|clip|coefficient|grad_norm|cost|energy|penalty|ratio|fraction|seconds|probability|scale|weight)/i.test(leaf);
            const integer=typeof value==='number'&&Number.isInteger(value)&&!fractional;
            const tinyLimits=project==='tinybrains'?{
                'training.gamma':[0.000000001,1],
                'training.gae_lambda':[0,1],
                'training.ppo_clip':[0.000000001,0.999999],
                'training.learning_rate':[0.000000001,1],
                'training.colony_batch_size':[1,65536],
                'training.rollout_batch_actions':[0,1048576],
                'training.rollout_shard_actions':[0,1048576],
                'training.completed_trajectory_pixels':[0,1000000000],
                'training.rollout_batch_pixels':[0,1000000000],
                'training.checkpoint_every':[1,1000000],
                'training.max_grad_norm':[0.000000001,1000000],
                'training.entropy_coefficient':[0,1000000],
                'training.value_coefficient':[0,1000000],
                'training.baseline_coefficient':[0,1000000],
                'environment.max_turns':[1,1000],
                'environment.timeout_seconds':[0.000000001,1000000000],
                'self_play.snapshot_every':[1,1000000000],
                'self_play.max_snapshots':[1,1000000000],
            }[joined]:null;
            const courierLimits=project==='courier'?{
                width:[4,32],height:[4,32],
                initial_energy:[1,100000],max_energy:[1,100000],
                energy_per_delivery:[1,100000],
                move_cost:[0.01,100],survival_scale:[1,100000],
                evaluation_steps:[16,8192],
            }[joined]:null;
            const limits=tinyLimits||courierLimits;
            const positive=/(learning_rate|batch_size|buffer_size|epochs|colony_batch_size|turns|timeout|count|size|radius)/.test(leaf);
            const min=typeof value==='boolean'?undefined:limits?limits[0]:
                positive?(leaf==='learning_rate'?0.000000001:1):value<0?-1000000000:0;
            const max=typeof value==='boolean'?undefined:limits?limits[1]:
                leaf==='learning_rate'?1:1000000000;
            fields.push({key:joined,section:project==='tinybrains'
                    ?path[0]==='training'?'training':'environment'
                    :TRAINING.test(joined)?'training':'environment',
                label:joined==='training.checkpoint_every'
                    ?'Save training checkpoint every N PPO updates'
                    :joined==='training.completed_trajectory_pixels'
                    ?'Completed-trajectory board pixels per PPO update (legacy)'
                    :joined==='training.completed_trajectories'
                    ?'Use completed trajectories'
                    :joined==='training.rollout_batch_pixels'
                    ?'Board pixels per PPO update (0 = ant decisions)'
                    :key.replace(/_/g,' ').replace(/\b\w/g,c=>c.toUpperCase()),
                type:typeof value==='boolean'?'boolean':integer?'integer':'number',
                default:value,...(typeof value==='number'?{min,max}:{})});
        }
    };
    visit(base,[]);
    // Older frozen colony-PPO specifications may omit this optional field.
    // The actual persistent optimizer defaults to 16 in that case.
    if(project==='tinybrains'&&base.training?.algorithm==='colony_ppo'&&
        base.training.colony_batch_size===undefined)
        fields.push({key:'training.colony_batch_size',section:'training',
            label:'Colony PPO minibatch size',type:'integer',
            default:16,min:1,max:65536});
    if(project==='tinybrains'&&base.training?.algorithm==='colony_ppo') {
        for(const [key,label] of [
            ['rollout_batch_actions','PPO rollout decision target (0 = profile default)'],
            ['rollout_shard_actions','Async rollout shard decisions (0 = automatic)'],
        ]) {
            if(base.training[key]===undefined)
                fields.push({key:'training.'+key,section:'training',
                    label,type:'integer',default:0,min:0,max:1048576});
        }
    }
    if(project==='tinybrains'&&base.training?.algorithm==='colony_ppo'&&
        base.training.completed_trajectory_pixels===undefined)
        fields.push({key:'training.completed_trajectory_pixels',section:'training',
            label:'Completed-trajectory board pixels per PPO update (0 = disabled)',
            type:'integer',default:0,min:0,max:1000000000});
    if(project==='tinybrains'&&base.training?.algorithm==='colony_ppo') {
        const legacy=base.training.completed_trajectory_pixels||0;
        if(base.training.completed_trajectories===undefined)
            fields.push({key:'training.completed_trajectories',section:'training',
                label:'Use completed trajectories',type:'boolean',default:legacy>0});
        if(base.training.rollout_batch_pixels===undefined)
            fields.push({key:'training.rollout_batch_pixels',section:'training',
                label:'Board pixels per PPO update (0 = ant decisions)',type:'integer',
                default:legacy,min:0,max:1000000000});
    }
    if(fields.length>128)throw Error('Installed configuration has too many editable fields.');
    return fields;
}
function applyOverrides(config,project,overrides) {
    if(overrides===undefined)return JSON.parse(JSON.stringify(config));
    if(!overrides||typeof overrides!=='object'||Array.isArray(overrides))
        throw Error('Design overrides must be a keyed object.');
    const fields=new Map(fieldsFor(config,project).map(field=>[field.key,field]));
    if(Object.keys(overrides).length>128)
        throw Error('Too many design overrides.');
    const result=JSON.parse(JSON.stringify(config));
    const root=project==='tinybrains'?result.model_config:result;
    for(const [key,value] of Object.entries(overrides)) {
        const field=fields.get(key);
        if(!field)throw Error('Unsupported '+project+' design parameter: '+key);
        if(field.type==='boolean'?typeof value!=='boolean':
            field.type==='enum'?typeof value!=='string'||!field.options.includes(value):
            typeof value!=='number'||!Number.isFinite(value)||
            field.type==='integer'&&!Number.isSafeInteger(value)||
            value<field.min||value>field.max)
            throw Error('Invalid value for design parameter '+key+'.');
        if(['training.completed_trajectory_pixels','training.rollout_batch_pixels'].includes(key)&&value!==0&&value<65536)
            throw Error('Board-pixel budget must be 0 or at least 65536.');
        const segments=key.split('.');
        let target=root;
        for(const part of segments.slice(0,-1)) {
            if(!Object.hasOwn(target,part)||!target[part]||
                typeof target[part]!=='object'||Array.isArray(target[part]))
                throw Error('Design parameter path changed: '+key);
            target=target[part];
        }
        if(!Object.hasOwn(target,segments.at(-1))&&
            !(project==='tinybrains'&&[
                'training.colony_batch_size','training.rollout_batch_actions',
                'training.rollout_shard_actions','training.completed_trajectory_pixels',
                'training.completed_trajectories','training.rollout_batch_pixels'].includes(key)&&
                target.algorithm==='colony_ppo'))
            throw Error('Design parameter missing: '+key);
        target[segments.at(-1)]=value;
    }
    return result;
}
function described(config,project) {
    const fields=fieldsFor(config,project);
    // Agent capabilities must use the exact schema accepted by the Hub.
    // Invalid optional Design controls must never prevent an authenticated
    // worker heartbeat or disconnect its unrelated training adapters.
    const approved=fields.filter(validField).slice(0,128);
    if(approved.length!==fields.length)
        console.warn('[hub-design] Ignoring invalid or excessive optional '+project+
            ' Design controls ('+(fields.length-approved.length)+').');
    return {version:1,fields:approved};
}
// An authenticated worker describes locally installed, approved defaults.
// Reject malformed descriptions before they become UI or placement evidence.
function validField(field) {
    if(!field||typeof field!=='object'||Array.isArray(field)||
        typeof field.key!=='string'||!/^[a-z][a-z0-9_]*(?:\.[a-z][a-z0-9_]*){0,6}$/i.test(field.key)||
        typeof field.label!=='string'||field.label.length>100||
        !['training','environment'].includes(field.section)||
        !['number','integer','boolean','enum'].includes(field.type))
        return false;
    if(field.type==='boolean')return typeof field.default==='boolean';
    if(field.type==='enum')return typeof field.default==='string'&&
        Array.isArray(field.options)&&field.options.length>=2&&
        field.options.length<=16&&field.options.every(option=>
            typeof option==='string'&&option.length>0&&option.length<=80)&&
        new Set(field.options).size===field.options.length&&
        field.options.includes(field.default);
    return typeof field.default==='number'&&Number.isFinite(field.default)&&
        typeof field.min==='number'&&Number.isFinite(field.min)&&
        typeof field.max==='number'&&Number.isFinite(field.max)&&
        field.min<=field.default&&field.default<=field.max&&
        field.min<=field.max&&
        (field.type!=='integer'||[field.min,field.max,field.default]
            .every(Number.isSafeInteger));
}
function validateCatalog(raw,installed=[],approved={}) {
    if(raw==null)return {};
    if(!raw||typeof raw!=='object'||Array.isArray(raw)||
        Object.keys(raw).some(key=>!['courier','tinybrains','bees_native','bees_rollout'].includes(key)))
        throw Error('Invalid project Design catalogue structure.');
    // The authenticated agent heartbeat bounds the entire request body.
    // Validate each advertised role and metric below without imposing a
    // second aggregate byte ceiling on mixed-worker capability catalogues.
    const validateFields=entry=>{
        if(!entry||entry.version!==1||!Array.isArray(entry.fields)||
            entry.fields.length>128||entry.fields.some(field=>!validField(field))||
            new Set(entry.fields.map(field=>field.key)).size!==entry.fields.length)
            throw Error('Invalid project Design field definitions.');
        return {version:1,fields:entry.fields.map(field=>({...field}))};
    };
    // Metric capabilities are advertised by the installed adapter, never
    // inferred from generic metric names or previously selected job settings.
    const metricGroups=new Set(['base','colony','evolution','communication',
        'speed','patches','reporting','remote_rollouts','gpu']);
    const metricCatalog=value=>{
        if(value===undefined)return {};
        if(!value||typeof value!=='object'||Array.isArray(value)||
            Object.keys(value).some(key=>!metricGroups.has(key)))
            throw Error('Invalid installed metric capability catalogue.');
        const entries=Object.entries(value),seen=new Set();
        // The enclosing authenticated heartbeat already has a byte budget.
        // Do not impose an additional arbitrary metric-count ceiling.
        for(const [group,names] of entries) {
            if(!Array.isArray(names)||
                names.some(name=>typeof name!=='string'||
                    !/^[a-z][a-z0-9_]{0,63}$/.test(name)||
                    seen.has(name)||!(seen.add(name))))
                throw Error('Invalid or duplicate metric capability in '+group+'.');
        }
        return Object.fromEntries(entries.map(([key,names])=>[key,names.slice()]));
    };
    const result={};
    if(raw.courier!==undefined) {
        if(!installed.includes('courier')||!/^[0-9a-f]{64}$/.test(raw.courier.config_sha256))
            throw Error('Courier Design defaults require the installed adapter digest.');
        if(raw.courier.training_schema_sha256!==undefined&&
            !/^[0-9a-f]{64}$/.test(raw.courier.training_schema_sha256))
            throw Error('Courier PPO Design settings require an approved training schema digest.');
        const fields=validateFields(raw.courier);
        const curriculum=raw.courier.curriculum_fields??[];
        const approvedFields=new Set(fields.fields.filter(field=>
            field.section==='environment').map(field=>field.key));
        if(!Array.isArray(curriculum)||curriculum.length>64||
            new Set(curriculum).size!==curriculum.length||
            curriculum.some(key=>typeof key!=='string'||!approvedFields.has(key)))
            throw Error('Courier curriculum capabilities must name approved environment fields.');
        result.courier={...fields,
            config_sha256:raw.courier.config_sha256,
            curriculum_fields:curriculum.slice(),
            metric_catalog:metricCatalog(raw.courier.metric_catalog),
            ...(raw.courier.training_schema_sha256
                ?{training_schema_sha256:raw.courier.training_schema_sha256}:{})};
    }
    const unityActivation=entry=>{
        if(entry.activation_status===undefined)return {};
        if(!['active','pending','failed'].includes(entry.activation_status)||
            !/^[a-f0-9]{64}$/.test(String(entry.loaded_release_sha256||''))||
            !/^[A-Za-z0-9._-]{1,160}$/.test(String(entry.loaded_build_id||''))||
            (entry.selected_release_sha256!==undefined&&
                !/^[a-f0-9]{64}$/.test(entry.selected_release_sha256))||
            (entry.activation_issue!==undefined&&
                (typeof entry.activation_issue!=='string'||entry.activation_issue.length>180||
                    /[\r\n\x00]/.test(entry.activation_issue))))
            throw Error('Invalid Bees Unity local activation observation.');
        return {activation_status:entry.activation_status,
            loaded_release_sha256:entry.loaded_release_sha256,loaded_build_id:entry.loaded_build_id,
            ...(entry.selected_release_sha256?{selected_release_sha256:entry.selected_release_sha256}:{}),
            ...(entry.activation_issue?{activation_issue:entry.activation_issue}:{})};
    };
    if(raw.bees_native!==undefined) {
        const entry=raw.bees_native;
        if(!installed.includes('bees_native')||
            !/^[0-9a-f]{64}$/.test(String(entry?.worker_sha256||''))||
            !/^[0-9a-f]{64}$/.test(String(entry?.trainer_sha256||''))||
            !/^[0-9a-f]{64}$/.test(String(entry?.runtime_version||'')))
            throw Error('Bees native Design defaults require pinned Unity worker and MA-POCA trainer SHA-256 values.');
        if(entry.wan_release_sha256!==undefined&&
            !/^[0-9a-f]{64}$/.test(entry.wan_release_sha256))
            throw Error('Bees WAN source release must use a pinned content digest.');
        if(entry.worker_payload_sha256!==undefined&&
            !/^[0-9a-f]{64}$/.test(entry.worker_payload_sha256))
            throw Error('Bees game package requires a complete Unity player content hash.');
        if(entry.wan_key_fingerprint!==undefined&&
            !/^[0-9a-f]{64}$/.test(entry.wan_key_fingerprint))
            throw Error('Bees WAN private key identity must be a pinned SHA-256 fingerprint.');
        if((entry.wan_tailnet_host!==undefined||entry.wan_broker_port!==undefined)&&
            (!entry.wan_key_fingerprint||!isTailnetIPv4(entry.wan_tailnet_host)||
             brokerPort(entry.wan_broker_port)!==entry.wan_broker_port))
            throw Error('Bees WAN direct broker must advertise a trusted tailnet endpoint.');
        if(entry.native_job_protocol!==undefined&&
            (!Number.isSafeInteger(entry.native_job_protocol)||entry.native_job_protocol<0))
            throw Error('Invalid Bees native job protocol.');
        if(entry.local_to_wan_continuation!==undefined&&typeof entry.local_to_wan_continuation!=='boolean')
            throw Error('Invalid local-to-WAN Bees continuation capability.');
        if(entry.wan_to_local_continuation!==undefined&&typeof entry.wan_to_local_continuation!=='boolean')
            throw Error('Invalid WAN-to-local Bees continuation capability.');
        if(entry.docker_gpu_start!==undefined&&typeof entry.docker_gpu_start!=='boolean')
            throw Error('Invalid Bees Docker GPU Start capability.');
        if(entry.historical_checkpoint_pool!==undefined&&typeof entry.historical_checkpoint_pool!=='boolean')
            throw Error('Invalid Bees historical checkpoint pool capability.');
        if(entry.curriculum_experience_sampling!==undefined&&typeof entry.curriculum_experience_sampling!=='boolean')
            throw Error('Invalid Bees curriculum sampling capability.');
        if(entry.curriculum_opponent_pools!==undefined&&typeof entry.curriculum_opponent_pools!=='boolean')
            throw Error('Invalid Bees curriculum opponent pools capability.');
        if(entry.faction_balanced_evaluation!==undefined&&typeof entry.faction_balanced_evaluation!=='boolean')
            throw Error('Invalid Bees faction-balanced evaluation capability.');
        const compatibleRuntimes=entry.compatible_opponent_runtimes;
        if(compatibleRuntimes!==undefined&&(!Array.isArray(compatibleRuntimes)||
            new Set(compatibleRuntimes).size!==compatibleRuntimes.length||
            !compatibleRuntimes.includes(entry.runtime_version)||
            compatibleRuntimes.some(version=>typeof version!=='string'||!(/^[0-9a-f]{64}$/).test(version))))
            throw Error('Invalid compatible Bees opponent runtime catalogue.');
        result.bees_native={...validateFields(entry),...unityActivation(entry),
            ...(compatibleRuntimes?{compatible_opponent_runtimes:compatibleRuntimes.slice()}:{}),
            ...(entry.faction_balanced_evaluation===true?{faction_balanced_evaluation:true}:{}),
            ...(entry.curriculum_experience_sampling===true?{curriculum_experience_sampling:true}:{}),
            ...(entry.curriculum_opponent_pools===true?{curriculum_opponent_pools:true}:{}),
            ...(entry.historical_checkpoint_pool===true?{historical_checkpoint_pool:true}:{}),
            ...(entry.docker_gpu_start===true?{docker_gpu_start:true}:{}),
            ...(entry.local_to_wan_continuation===true?{local_to_wan_continuation:true}:{}),
            ...(entry.wan_to_local_continuation===true?{wan_to_local_continuation:true}:{}),
            native_job_protocol:entry.native_job_protocol??0,
            worker_sha256:entry.worker_sha256,
            trainer_sha256:entry.trainer_sha256,
            runtime_version:entry.runtime_version,
            ...(entry.worker_payload_sha256
                ?{worker_payload_sha256:entry.worker_payload_sha256}:{}),
            ...(entry.wan_key_fingerprint
                ?{wan_key_fingerprint:entry.wan_key_fingerprint,
                    wan_release_sha256:entry.wan_release_sha256,
                    ...(entry.wan_tailnet_host?{wan_tailnet_host:entry.wan_tailnet_host,
                        wan_broker_port:entry.wan_broker_port}:{})}:{}),
            metric_catalog:metricCatalog(entry.metric_catalog)};
    }
    if(raw.bees_rollout!==undefined) {
        const entry=raw.bees_rollout;
        if(!installed.includes('bees_rollout')||
            !['worker_sha256','worker_payload_sha256','wan_release_sha256',
                'trainer_sha256','runtime_version',
                'wan_key_fingerprint'].every(key=>
                    /^[0-9a-f]{64}$/.test(String(entry?.[key]||''))))
            throw Error('Bees remote actor must advertise exact Unity, PPO, runtime and WAN key hashes.');
        if(entry.cuda_enabled!==undefined&&
            typeof entry.cuda_enabled!=='boolean')
            throw Error('Bees WAN Windows CUDA option must be explicitly trusted.');
        if(entry.wan_forward_managed!==undefined&&
            typeof entry.wan_forward_managed!=='boolean')
            throw Error('Bees WAN actor SSH ownership must be a trusted boolean.');
        if(entry.wan_forward_managed===true&&
            !/^[a-z][a-z0-9_-]{0,47}$/.test(String(entry.wan_target_machine_id||''))||
            entry.wan_forward_managed!==true&&
                entry.wan_target_machine_id!==undefined)
            throw Error('Bees WAN actor SSH forward must have one pinned learner machine.');
        if((entry.wan_direct_host!==undefined||entry.wan_direct_port!==undefined)&&
            (entry.wan_forward_managed!==true||!isTailnetIPv4(entry.wan_direct_host)||
             brokerPort(entry.wan_direct_port)!==entry.wan_direct_port))
            throw Error('Bees actor direct broker must have one pinned tailnet address and port.');
        result.bees_rollout={...validateFields(entry),...unityActivation(entry),
            worker_sha256:entry.worker_sha256,
            worker_payload_sha256:entry.worker_payload_sha256,
            wan_release_sha256:entry.wan_release_sha256,
            trainer_sha256:entry.trainer_sha256,
            runtime_version:entry.runtime_version,
            wan_key_fingerprint:entry.wan_key_fingerprint,
            wan_forward_managed:entry.wan_forward_managed===true,
            ...(entry.wan_direct_host?{wan_direct_host:entry.wan_direct_host,wan_direct_port:entry.wan_direct_port}:{}),
            cuda_enabled:entry.cuda_enabled===true,
            metric_catalog:metricCatalog(entry.metric_catalog),
            ...(entry.wan_forward_managed===true
                ?{wan_target_machine_id:entry.wan_target_machine_id}:{})};
    }
    if(raw.tinybrains!==undefined) {
        const profiles=raw.tinybrains?.profiles;
        if(!installed.includes('tinybrains')||!profiles||
            typeof profiles!=='object'||Array.isArray(profiles)||
            Object.keys(profiles).length>32||
            Object.entries(profiles).some(([id,entry])=>!Object.hasOwn(approved,id)||
                entry?.profile_sha256!==approved[id]))
            throw Error('TinyBrains Design defaults require approved profile identities.');
        if(!/^[0-9a-f]{64}$/.test(raw.tinybrains.source_sha256))
            throw Error('TinyBrains Design requires its frozen source run specification.');
        const mapCatalog=raw.tinybrains.map_catalog??[];
        if(!Array.isArray(mapCatalog)||mapCatalog.length>128||
            new Set(mapCatalog.map(map=>map.id)).size!==mapCatalog.length||
            mapCatalog.some(map=>!map||typeof map!=='object'||
                Object.keys(map).sort().join(',')!=='id,players'||
                typeof map.id!=='string'||!/^[a-z0-9_-]{1,80}$/.test(map.id)||
                ![2,4,6].includes(map.players)))
            throw Error('TinyBrains map choices must be a bounded trusted board catalogue.');
        const opponentRows=raw.tinybrains.opponent_catalog??[];
        if(!Array.isArray(opponentRows)||opponentRows.length>48||
            new Set(opponentRows.map(row=>row?.id)).size!==opponentRows.length||
            opponentRows.some(row=>!row||typeof row!=='object'||
                typeof row.id!=='string'||typeof row.label!=='string'||
                !row.label||row.label.length>100||
                !/^(?:current|frozen|nano|micro|tinybrains_mini_batch128_v1|tinybrains_(?:mini|frozen)_[0-9a-f]{20})$/.test(row.id)||
                (row.id==='current'||row.id==='frozen'
                    ?row.model_sha256!==undefined||row.checkpoint_sha256!==undefined
                    :!/^[0-9a-f]{64}$/.test(row.model_sha256||'')||
                        row.checkpoint_sha256!==undefined&&
                            !/^[0-9a-f]{64}$/.test(row.checkpoint_sha256))))
            throw Error('Invalid approved training-opponent catalogue.');
        result.tinybrains={...validateFields(raw.tinybrains),
            source_sha256:raw.tinybrains.source_sha256,
            metric_catalog:metricCatalog(raw.tinybrains.metric_catalog),
            map_catalog:mapCatalog.map(map=>({...map})),
            opponent_catalog:(raw.tinybrains.opponent_catalog||[]).map(item=>({...item})),
            profiles:Object.fromEntries(Object.entries(profiles).map(([id,entry])=>
                [id,{profile_sha256:entry.profile_sha256}]))};
    }
    return result;
}
function supportsDesign(catalog,project,parameters) {
    const changes=parameters?.design_overrides;
    if(changes===undefined)return true;
    if(!changes||typeof changes!=='object'||Array.isArray(changes)||
        Object.keys(changes).length>128)return false;
    const entry=project==='courier'&&catalog?.courier?.config_sha256===parameters.config_sha256
        ?catalog.courier:project==='tinybrains'
            ?catalog?.tinybrains?.profiles?.[parameters.profile]:null;
    if(!entry||project==='tinybrains'&&
        (entry.profile_sha256!==parameters.profile_sha256||
            catalog.tinybrains.source_sha256!==parameters.design_source_sha256))
        return false;
    if(project==='courier') {
        const training=Object.keys(changes).some(key=>key.startsWith('training.'));
        if(training
            ?!catalog.courier.training_schema_sha256||
                parameters.training_schema_sha256!==catalog.courier.training_schema_sha256
            :parameters.training_schema_sha256!==undefined)
            return false;
    }
    const known=new Map((entry.fields||catalog?.tinybrains?.fields||[]).map(field=>[field.key,field]));
    return Object.entries(changes).every(([key,value])=>{
        const field=known.get(key);
        return field&&(field.type==='boolean'?typeof value==='boolean':
            field.type==='enum'?typeof value==='string'&&field.options.includes(value):
            typeof value==='number'&&Number.isFinite(value)&&
            value>=field.min&&value<=field.max&&
            (field.type!=='integer'||Number.isSafeInteger(value)));
    });
}
module.exports={fieldsFor,applyOverrides,described,validateCatalog,supportsDesign};
