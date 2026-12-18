'use strict';
const {validateEnvironmentArgs}=require('./experiment_hub_bees_environment');
const SHA=/^[a-f0-9]{64}$/;
const UUID=/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const SUITES=Object.freeze({'scripted-maps-v1':'bees_scripted_maps_v1',
    'scripted-coverage-v2':'bees_scripted_coverage_v2','design-v1':'bees_design_v1'});
// The same immutable checkpoint references are used by independent evaluation
// and by the native isolated learner's persistent historical pool.
function validateHistoricalOpponents(parameters) {
    const value=parameters.historical_opponents;
    if(value===undefined)return [];
    if(!Array.isArray(value)||value.length>64)
        throw Error('Select at most 64 frozen historical checkpoint opponents.');
    const seen=new Set();
    const opponents=value.map(o=>{
        if(!o||typeof o!=='object'||Array.isArray(o)||
            Object.keys(o).sort().join(',')!=='job_id,machine_id,model_sha256'||
            !UUID.test(String(o.job_id))||!SHA.test(String(o.model_sha256))||
            !/^[a-z][a-z0-9_-]{0,47}$/.test(String(o.machine_id))||seen.has(o.model_sha256))
            throw Error('Invalid or duplicate frozen historical checkpoint opponent.');
        seen.add(o.model_sha256);
        return {job_id:o.job_id,machine_id:o.machine_id,model_sha256:o.model_sha256};
    });
    if(new Set(opponents.map(o=>o.machine_id)).size>1)
        throw Error('Frozen historical opponents must be stored on one learner machine.');
    if(opponents.length&&parameters.local_collectors===0)
        throw Error('Frozen historical opponents require isolated local collectors.');
    return opponents;
}
function validateDefinition(parameters) {
    const value=parameters.evaluation_definition;
    const auto=parameters.curriculum_evaluation_opponents??0;
    if(!Number.isSafeInteger(auto)||auto<0||auto>64)
        throw Error('Automatic curriculum evaluation limit must be 0–64.');
    if(auto) {
        if(parameters.evaluation_profile!=='design-v1'||
            !(parameters.opponent_snapshot_interval>0||
                (parameters.opponent_snapshot_on_stage_change??1)===1&&parameters.curriculum)||
            !value||Object.keys(value).sort().join(',')!=='environment_args,faction_balanced,opponents'||
            !Array.isArray(value.environment_args)||value.environment_args.length||
            !Array.isArray(value.opponents)||value.opponents.length||value.faction_balanced!==true)
            throw Error('Automatic evaluation requires an enabled opponent snapshot schedule and no manual evaluation environment or opponents.');
        return {environment_args:[],opponents:[],faction_balanced:true};
    }
    if(parameters.evaluation_profile!=='design-v1') {
        if(value!==undefined)throw Error('Custom Bees evaluation definition requires the saved Design evaluation profile.');
        return null;
    }
    if(!value||typeof value!=='object'||Array.isArray(value)||
        !['environment_args,opponents','environment_args,faction_balanced,opponents'].includes(Object.keys(value).sort().join(','))||
        (Object.hasOwn(value,'faction_balanced')&&value.faction_balanced!==true)||
        !Array.isArray(value.opponents)||value.opponents.length<1||value.opponents.length>8)
        throw Error('Bees Design evaluation requires a frozen environment and 1–8 opponents.');
    const args=validateEnvironmentArgs(value.environment_args);
    // Evaluation RNG is controlled by the suite, not a hidden training seed.
    if(args.some(a=>a.toLowerCase().startsWith('--rl-scenario-seed')))
        throw Error('Remove the explicit scenario seed from evaluation environment arguments; use the evaluation seed.');
    const identities=new Set();
    const opponents=value.opponents.map(o=>{
        if(typeof o==='string'&&['pursuit','strafe','stationary'].includes(o)) {
            if(identities.has(o))throw Error('Duplicate scripted opponent.');
            identities.add(o);return o;
        }
        if(!o||typeof o!=='object'||Array.isArray(o)||
            Object.keys(o).sort().join(',')!=='job_id,machine_id,model_sha256'||
            !UUID.test(String(o.job_id))||!SHA.test(String(o.model_sha256))||
            !/^[a-z][a-z0-9_-]{0,47}$/.test(String(o.machine_id))||
            identities.has(o.model_sha256))
            throw Error('Invalid or duplicate frozen Bees checkpoint opponent.');
        identities.add(o.model_sha256);
        return {job_id:o.job_id,machine_id:o.machine_id,model_sha256:o.model_sha256};
    });
    if(new Set(opponents.filter(o=>typeof o!=='string').map(o=>o.machine_id)).size>1)
        throw Error('Frozen Bees opponents must currently be stored on one learner machine.');
    const definition={environment_args:args,opponents,...(value.faction_balanced===true?{faction_balanced:true}:{})};
    if(Buffer.byteLength(JSON.stringify(canonicalConditions(definition)))>3000)
        throw Error('Bees evaluation environment and opponent definition exceeds its immutable receipt limit.');
    return definition;
}
function canonicalConditions(definition) {
    return {environment_args:definition.environment_args,
        opponents:definition.opponents.map(o=>typeof o==='string'?'scripted:'+o:'frozen:'+o.model_sha256),
        ...(definition.faction_balanced===true?{faction_balanced:true}:{})};
}
function casesFor(job) {
    if(job.evaluation_profile==='design-v1')return job.evaluation_definition.opponents.map((o,i)=>
        ['design_'+(i+1),typeof o==='string'?o:'frozen:'+o.model_sha256]);
    if(job.evaluation_profile==='scripted-maps-v1')return [
        ['small_1v1_pursuit','pursuit'],['medium_2v2_strafe','strafe'],
        ['large_4v4_pursuit','pursuit'],['wide_6v6_strafe','strafe']];
    if(job.evaluation_profile==='scripted-coverage-v2')return [1,2,3,4,5,6].flatMap(p=>
        [32,64,128,256].flatMap(s=>['pursuit','strafe'].map(o=>['p'+p+'_map'+s+'_'+o,o])));
    return [];
}
// Read-only work inventory shared by the local scheduler and authenticated
// native owner reports. Do not hash large models merely to discover work.
function hasPendingExternalEvaluation(root) {
    const fs=require('node:fs'),path=require('node:path');
    const checkpoint=path.join(root,'checkpoint-evaluations');
    if(!fs.existsSync(checkpoint))return false;
    if(fs.realpathSync(checkpoint)!==checkpoint||!fs.statSync(checkpoint).isDirectory())
        throw Error('External Bees checkpoint directory is redirected.');
    const pending=path.join(checkpoint,'pending');
    if(fs.existsSync(pending))return true;
    const queue=path.join(checkpoint,'queued');
    if(fs.existsSync(queue)) {
        if(fs.realpathSync(queue)!==queue||!fs.statSync(queue).isDirectory())
            throw Error('External Bees evaluation queue is redirected.');
        if(fs.readdirSync(queue).length)return true;
    }
    const final=path.join(checkpoint,'final-request.json');
    if(!fs.existsSync(final)||fs.existsSync(path.join(root,'policy-candidate'))||
        fs.existsSync(path.join(checkpoint,'candidate-export-error.json')))return false;
    if(fs.realpathSync(final)!==final||!fs.statSync(final).isFile()||fs.statSync(final).size>4096)
        throw Error('Invalid external Bees final request.');
    const identity=JSON.parse(fs.readFileSync(final,'utf8'));
    return SHA.test(String(identity.model_sha256||''))&&
        fs.existsSync(path.join(checkpoint,'completed',identity.model_sha256,'summary.json'));
}
module.exports={SUITES,validateDefinition,validateHistoricalOpponents,canonicalConditions,casesFor,hasPendingExternalEvaluation};
