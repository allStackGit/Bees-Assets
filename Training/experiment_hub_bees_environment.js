'use strict';

const {gzipSync}=require('node:zlib');

// Dedicated Unity options mirror RlOneVsOneTrainingOptions. The saved
// representation remains the native --rl-* argument list so existing job
// definitions, WAN actors and frozen Python runners share one contract.
const field=(key,label,type,def,min,max)=>({
    key:'environment_args.'+key,label,section:'environment',type,
    default:def,...(type==='number'||type==='integer'?{min,max}:{}),
});
const fields=Object.freeze([
    field('health_ratio','Starting health ratio','number',0.25,0.00001,1),
    field('map_size_min','Minimum map size','number',30,10,4096),
    field('map_size_max','Maximum map size','number',30,10,4096),
    field('initial_engagement_distance','Initial fleet-centre engagement distance (0 = random)','number',0,0,4096),
    field('ships_per_side_min','Minimum ships per side','integer',1,1,64),
    field('ships_per_side_max','Maximum ships per side','integer',1,1,64),
    field('episode_timeout','Episode timeout (seconds)','integer',120,1,86400),
    field('decision_period','Physics steps per decision','integer',5,1,1000),
    {...field('matchup_mode','Matchup selection','enum','fixed'),options:['fixed','sampled']},
    field('collision_asteroid_spawn_seconds_min','Minimum collision asteroid spawn interval (seconds)','number',0,0,86400),
    field('collision_asteroid_spawn_seconds_max','Maximum collision asteroid spawn interval (seconds; both 0 disables)','number',0,0,86400),
    field('static_obstacles','Static obstacles','boolean',false),
    field('mining_asteroids','Mining asteroids','boolean',false),
    field('disable_movement','Disable movement for both teams','boolean',false),
    field('disable_agent_movement','Disable learner movement','boolean',false),
    field('disable_opponent_movement','Disable opponent movement','boolean',false),
    field('log_communications','Communication logging','boolean',false),
]);
// Old frozen jobs and standalone recipes remain readable. These flags
// are no longer Design controls; the Hub's metric selection owns them.
const legacyLoggingFields=[
    field('log_episodes','Episode logging','boolean',true),
    ...['combat','aim','aim_directions','visibility','environment','rewards','policy']
        .map(key=>field('log_'+key,'Log '+key.replaceAll('_',' '),'boolean',true)),
];
const flagFor=f=>'--rl-'+f.key.split('.')[1].replaceAll('_','-');
const legacyLoggingFlags=new Set(legacyLoggingFields.map(flagFor));
const byFlag=new Map([...fields,...legacyLoggingFields,
    field('collision_asteroid_spawn_seconds','Collision asteroid spawn interval','number',0,0,86400)]
    .map(f=>[flagFor(f),f]));
function stripMetricLoggingArgs(args) {
    if(!Array.isArray(args))return args;
    return args.filter(arg=>typeof arg!=='string'||!legacyLoggingFlags.has(arg.split('=')[0].toLowerCase()));
}
function stripMetricLoggingCurriculum(plan) {
    if(!plan||!Array.isArray(plan.stages))return plan;
    return {...plan,stages:plan.stages.map(stage=>stage&&Object.hasOwn(stage,'environment_args')
        ?{...stage,environment_args:stripMetricLoggingArgs(stage.environment_args)}:stage)};
}
const bools={true:true,on:true,yes:true,'1':true,false:false,off:false,no:false,'0':false};
const numeric=/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i;
const rosterNames={
    '--rl-bee-ship-types':new Set(['beehive','bumblebee','carpenterbee','honeybee','hornet','leafcutter','queen','wasp','yellowjacket']),
    '--rl-human-ship-types':new Set(['barge','carrier','cruiser','dreadnought','factory','firebarge','flagship','frigate','gunship','scout','warpgate','beacon','drone','striker','humantarget']),
};
function validateEnvironmentArgs(args=[]) {
    if(!Array.isArray(args)||args.length>32)throw Error('Bees environment accepts at most 32 options.');
    const values=new Map();
    for(const arg of args) {
        if(typeof arg!=='string'||arg.length>256||/[\r\n\x00]/.test(arg))
            throw Error('Invalid Bees Unity environment option.');
        const i=arg.indexOf('=');
        const flag=(i<0?arg:arg.slice(0,i)).toLowerCase();
        const raw=i<0?null:arg.slice(i+1);
        if(values.has(flag))throw Error('Duplicate Bees Unity option: '+flag);
        const f=byFlag.get(flag);
        let value;
        if(f?.type==='boolean') {
            const token=raw===null?'true':raw.toLowerCase();
            if(!Object.hasOwn(bools,token))throw Error('Invalid boolean for '+flag);
            value=bools[token];
        }else if(f?.type==='enum') {
            value=raw?.toLowerCase();
            if(!f.options.includes(value))throw Error('Invalid matchup mode.');
        }else if(f||flag==='--rl-map-size'||flag==='--rl-scenario-seed'||flag==='--rl-ships-per-side') {
            const min=f?.min??(flag==='--rl-map-size'?10:flag==='--rl-ships-per-side'?1:0);
            const max=f?.max??(flag==='--rl-map-size'?4096:flag==='--rl-ships-per-side'?64:2147483647);
            const integer=f?.type==='integer'||flag==='--rl-scenario-seed'||flag==='--rl-ships-per-side';
            value=Number(raw);
            if(raw===null||!numeric.test(raw)||!Number.isFinite(value)||value<min||value>max||
                integer&&!Number.isSafeInteger(value))throw Error('Invalid numeric value for '+flag);
        }else if(Object.hasOwn(rosterNames,flag)) {
            const names=raw?.split(',').map(x=>x.trim().replace(/[-_ ]/g,'').toLowerCase())||[];
            if(!names.length||names.length>64||names.some(x=>!rosterNames[flag].has(x)))
                throw Error('Invalid ship roster for '+flag);
            value=names;
        }else throw Error('Unsupported Bees training option: '+flag);
        values.set(flag,value);
    }
    const lo=values.get('--rl-map-size-min'),hi=values.get('--rl-map-size-max');
    if((lo===undefined)!==(hi===undefined)||lo!==undefined&&(
        lo>hi||values.has('--rl-map-size')))
        throw Error('Set both map range endpoints in ascending order, or one fixed map size.');
    const asteroidMin=values.get('--rl-collision-asteroid-spawn-seconds-min');
    const asteroidMax=values.get('--rl-collision-asteroid-spawn-seconds-max');
    if((asteroidMin===undefined)!==(asteroidMax===undefined)||asteroidMin!==undefined&&(
        asteroidMin>asteroidMax||asteroidMin===0&&asteroidMax!==0||
        values.has('--rl-collision-asteroid-spawn-seconds')))
        throw Error('Set both collision asteroid interval bounds to ordered positive seconds (or both zero), or one fixed interval.');
    const mode=values.get('--rl-matchup-mode')??'fixed';
    const shipMin=values.get('--rl-ships-per-side-min'),shipMax=values.get('--rl-ships-per-side-max');
    if((shipMin===undefined)!==(shipMax===undefined)||shipMin!==undefined&&(
        shipMin>shipMax||values.has('--rl-ships-per-side')))
        throw Error('Set both ship count bounds in ascending order, or one fixed ship count.');
    const ships=shipMin??values.get('--rl-ships-per-side')??1;
    const variableShips=shipMin!==undefined&&shipMin!==shipMax;
    const distance=values.get('--rl-initial-engagement-distance')??0;
    if(distance>0&&distance>=(lo??values.get('--rl-map-size')??30))
        throw Error('Initial engagement distance must be smaller than the minimum map size, with space for both fleets.');
    for(const key of Object.keys(rosterNames)) {
        const roster=values.get(key);
        if(roster&&(mode==='fixed'&&roster.length!==1&&(variableShips||roster.length!==ships)||
            mode==='sampled'&&new Set(roster).size!==roster.length))
            throw Error('Fixed rosters require one repeated type or one type per ship; sampled pools must be unique.');
    }
    return args.slice();
}

function mergeEnvironmentArgs(base,overrides) {
    if(!Array.isArray(overrides)||overrides.length>32)
        throw Error('Curriculum stage overrides must be a list of at most 32 Unity options.');
    const flags=new Map();
    const flag=arg=>arg.split('=')[0].toLowerCase();
    for(const arg of validateEnvironmentArgs(base))flags.set(flag(arg),arg);
    const changes=new Map();
    for(const arg of overrides) {
        if(typeof arg!=='string'||arg.length>256||/[\r\n\x00]/.test(arg))
            throw Error('Invalid curriculum environment override.');
        const key=flag(arg);
        if(changes.has(key))throw Error('Duplicate curriculum environment override: '+key);
        changes.set(key,arg);
    }
    const fixed='--rl-map-size',lo='--rl-map-size-min',hi='--rl-map-size-max';
    if(changes.has(fixed)&&(changes.has(lo)||changes.has(hi)))
        throw Error('A curriculum stage cannot set both a fixed map size and a map range.');
    if(changes.has(fixed)) {flags.delete(lo);flags.delete(hi);}
    if(changes.has(lo)||changes.has(hi))flags.delete(fixed);
    const shipFixed='--rl-ships-per-side',shipLo='--rl-ships-per-side-min',shipHi='--rl-ships-per-side-max';
    if(changes.has(shipFixed)&&(changes.has(shipLo)||changes.has(shipHi)))
        throw Error('A curriculum stage cannot set both a fixed ship count and a ship count range.');
    if(changes.has(shipFixed)){flags.delete(shipLo);flags.delete(shipHi);}
    if(changes.has(shipLo)||changes.has(shipHi))flags.delete(shipFixed);
    const asteroidFixed='--rl-collision-asteroid-spawn-seconds',asteroidLo=asteroidFixed+'-min',asteroidHi=asteroidFixed+'-max';
    if(changes.has(asteroidFixed)&&(changes.has(asteroidLo)||changes.has(asteroidHi)))
        throw Error('A curriculum stage cannot set both a fixed asteroid interval and an interval range.');
    if(changes.has(asteroidFixed)){flags.delete(asteroidLo);flags.delete(asteroidHi);}
    if(changes.has(asteroidLo)||changes.has(asteroidHi))flags.delete(asteroidFixed);
    for(const [key,arg] of changes)flags.set(key,arg);
    return validateEnvironmentArgs([...flags.values()]);
}
// A saved Design owns one curriculum definition. Stage numbers are one-based.
// A stage inherits the immediately preceding resolved environment; replay
// references always point to complete earlier environments, not their deltas.
function curriculumTransportJson(plan) {
    return JSON.stringify(plan).replace(/[^\x00-\x7e]/g,ch=>
        '\\u'+ch.charCodeAt(0).toString(16).padStart(4,'0'));
}
function curriculumNeedsCompression(plan) {
    // Reserve room for seed, assignment metadata and the argument prefix.
    return curriculumTransportJson(plan).length>19500;
}
function resolveCurriculum(base,plan) {
    if(!plan||typeof plan!=='object'||Array.isArray(plan)||
        Object.keys(plan).some(k=>!['schema_version','replay_fraction','stages'].includes(k))||
        plan.schema_version!==1||!Array.isArray(plan.stages)||
        plan.stages.length<1||plan.stages.length>64)
        throw Error('Bees curriculum requires schema version 1 and 1–64 stages.');
    const fraction=plan.replay_fraction??0.2;
    if(typeof fraction!=='number'||!Number.isFinite(fraction)||fraction<0||fraction>=1)
        throw Error('Earlier-environment fraction must be at least 0 and less than 1.');
    let args=validateEnvironmentArgs(base),total=0,latestRatio;
    const resolved=[];
    for(const [i,stage] of plan.stages.entries()) {
        const index=i+1;
        if(!stage||typeof stage!=='object'||Array.isArray(stage)||
            Object.keys(stage).some(k=>!['name','steps','environment_args','replay_stages','self_play_latest_ratio'].includes(k))||
            typeof stage.name!=='string'||!stage.name.trim()||stage.name.length>100||
            /[\r\n\x00]/.test(stage.name)||
            !Number.isSafeInteger(stage.steps)||stage.steps<1000||
            stage.steps>100000000000-total)
            throw Error('Invalid Bees curriculum stage '+index+': use a name and 1,000 or more steps within the total 100 billion step limit.');
        const title=stage.name.trim();
        const earlier=stage.replay_stages??[];
        if(!Array.isArray(earlier)||new Set(earlier).size!==earlier.length||
            earlier.some(n=>!Number.isSafeInteger(n)||n<1||n>=index))
            throw Error('Curriculum stage '+index+' may replay only distinct earlier stage numbers.');
        if(Object.hasOwn(stage,'self_play_latest_ratio')) {
            const ratio=stage.self_play_latest_ratio;
            if(typeof ratio!=='number'||!Number.isFinite(ratio)||ratio<0||ratio>1)
                throw Error('Curriculum stage '+index+' latest opponent probability must be in [0, 1].');
            latestRatio=ratio;
        }
        args=mergeEnvironmentArgs(args,stage.environment_args??[]);
        const start=total;total+=stage.steps;
        resolved.push({index,name:title,steps:stage.steps,start_step:start,end_step:total,
            environment_args:args.slice(),replay_stages:earlier.slice(),
            replay_fraction:earlier.length?fraction:0,
            ...(latestRatio===undefined?{}:{self_play:{latest_ratio:latestRatio}})});
    }
    const result={total_steps:total,stages:resolved};
    // Repeated inherited options compress well. Keep the portable command
    // budget on the transmitted bytes, not the resolved curriculum.
    if(curriculumNeedsCompression(result)&&
        gzipSync(curriculumTransportJson(result),{level:6}).toString('base64').length>19500)
        throw Error('Compressed Bees curriculum exceeds the portable Unity command-line budget.');

    return result;
}

// Compare the experienced prefix at the verified checkpoint, not the
// abandoned future schedule. Keep stage indices, scenario settings and
// replay choices stable for the learning steps already represented.
function curriculumExtends(previous,current,checkpointStep) {
    if(!Number.isSafeInteger(checkpointStep)||checkpointStep<0)return false;
    if(previous==null||current==null)return previous==null&&current==null;
    const old=stripMetricLoggingCurriculum(previous);
    const next=stripMetricLoggingCurriculum(current);
    if(!old.stages.length||next.total_steps<=checkpointStep)return false;
    const {isDeepStrictEqual}=require('node:util');
    const comparable=({name,...stage})=>({...stage,
        environment_args:stage.environment_args.slice().sort()});
    for(const [i,stage] of old.stages.entries()) {
        // A boundary at the checkpoint itself has no learning steps yet.
        if(stage.start_step>=checkpointStep)break;
        const candidate=next.stages[i];
        if(!candidate)return false;
        // Preserve completed intervals. For the stage containing the
        // checkpoint, permit a different future end, but not a retroactive
        // transition. Preserve the existing final-stage extension rule,
        // including checkpoints that overshot the original budget.
        const active=stage.end_step>checkpointStep;
        const final=i===old.stages.length-1;
        if(active||final) {
            const minimum=active?checkpointStep:stage.end_step;
            if(candidate.end_step<minimum||candidate.end_step<checkpointStep&&final)
                return false;
            if(!isDeepStrictEqual(comparable(stage),comparable({...candidate,
                steps:stage.steps,end_step:stage.end_step})))return false;
        }else if(!isDeepStrictEqual(comparable(stage),comparable(candidate)))return false;
    }
    return true;
}

module.exports={fields,validateEnvironmentArgs,mergeEnvironmentArgs,resolveCurriculum,
    stripMetricLoggingArgs,stripMetricLoggingCurriculum,curriculumExtends,curriculumNeedsCompression};
