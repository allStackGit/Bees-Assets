#!/usr/bin/env node
'use strict';

// Explicit, read-only capture of global versioned gameplay settings. No
// training worker contacts the server to refresh its immutable snapshot.
const fs=require('node:fs');
const path=require('node:path');
const crypto=require('node:crypto');
const names=['configuration','starting-settings','ship-stats'];
const MAX_BYTES=8*1024*1024;
const assetsRoot=path.resolve(__dirname,'..');
function versionFor(root) {
    const value=/public const int Version = (\d+);/.exec(
        fs.readFileSync(path.join(root,'Scripts','ConfigData.cs'),'utf8'));
    if(!value)throw Error('Cannot establish the exact Unity settings version.');
    return Number(value[1]);
}
function validateSnapshot(value,version) {
    const object=v=>v&&typeof v==='object'&&!Array.isArray(v);
    const settings=value?.settings;
    if(!object(value)||value.schema_version!==1||value.settings_version!==version||
        value.user_id!=='0'||!object(settings)||
        Object.keys(settings).sort().join(',')!==names.slice().sort().join(',')||
        !object(settings.configuration)||!object(settings['starting-settings'])||
        !Array.isArray(settings['ship-stats'])||!settings['ship-stats'].length||
        settings.configuration.IsDeadVersion!==false||
        !Number.isFinite(settings.configuration.RotationMultiplier)||
        settings.configuration.RotationMultiplier<=0||
        !Number.isFinite(settings.configuration.TimeScale)||settings.configuration.TimeScale<=0||
        settings.configuration.HumanSide===settings.configuration.BeeSide||
        !Array.isArray(settings.configuration.CensoredWords)||
        !Array.isArray(settings['starting-settings'].SupplyCapacity))
        throw Error('Snapshot is incomplete or incompatible with Unity settings version '+version+'.');
    return value;
}
function readSnapshot(file,root=assetsRoot) {
    if(!fs.existsSync(file))
        throw Error('No frozen training settings snapshot at '+file+
            '. Run Training/bees_capture_training_settings.js explicitly or supply --settings-snapshot.');
    const stat=fs.lstatSync(file);
    if(!stat.isFile()||stat.isSymbolicLink()||stat.size>MAX_BYTES)
        throw Error('Training settings snapshot must be a regular file under 8 MiB.');
    const bytes=fs.readFileSync(file);
    if(bytes.length>MAX_BYTES)throw Error('Training settings snapshot exceeds 8 MiB.');
    validateSnapshot(JSON.parse(bytes.toString('utf8')),versionFor(root));
    return bytes;
}
async function capture(url,version) {
    if(typeof WebSocket!=='function')
        throw Error('Use Node.js 22+ or enable its WebSocket client with --experimental-websocket.');
    const endpoint=new URL(url);
    if(!['ws:','wss:'].includes(endpoint.protocol)||endpoint.username||endpoint.password)
        throw Error('Use the approved Bees settings WebSocket endpoint, without credentials in the URL.');
    const settings={};
    await new Promise((resolve,reject)=>{
        const ws=new WebSocket(endpoint.href);
        const requests=new Map(names.map(name=>[crypto.randomInt(1,2**30),name]));
        if(requests.size!==names.length){ws.close();reject(Error('Request identity collision. Retry capture.'));return;}
        let done=false;
        const finish=error=>{
            if(done)return;
            done=true;clearTimeout(timer);
            try{ws.close();}catch{}
            if(error)reject(error);else resolve();
        };
        const timer=setTimeout(()=>finish(Error('Timed out retrieving all three global settings payloads.')),30000);
        ws.addEventListener('open',()=>{
            for(const [hash,name] of requests)
                ws.send(JSON.stringify({Type:'get-settings',Hash:hash,UserId:'0',
                    DataFile:name,Version:version,AuthTicket:null}));
        });
        ws.addEventListener('message',event=>{
            try {
                if(typeof event.data!=='string'||Buffer.byteLength(event.data)>MAX_BYTES)
                    throw Error('Invalid settings response size or format.');
                const response=JSON.parse(event.data);
                const name=requests.get(response.Hash);
                if(!name||response.Type!=='get-settings'||String(response.UserId)!=='0'||
                    response.Filename!==name||typeof response.Contents!=='string')
                    throw Error('Server did not return the requested global settings: '+(name||'unknown'));
                settings[name]=JSON.parse(response.Contents);
                requests.delete(response.Hash);
                if(!requests.size)finish();
            }catch(error){finish(error);}
        });
        ws.addEventListener('error',()=>finish(Error('Cannot connect to the approved settings server '+endpoint.host+'.')));
        ws.addEventListener('close',()=>finish(Error('Settings connection closed before capture completed.')));
    });
    return validateSnapshot({schema_version:1,settings_version:version,user_id:'0',
        source:endpoint.href,captured_utc:new Date().toISOString(),settings},version);
}
async function main(argv=process.argv.slice(2)) {
    const source=fs.readFileSync(path.join(assetsRoot,'Scripts','ConfigData.cs'),'utf8');
    const host=/public const string LocalServerHostname = "([^"]+)";/.exec(source)?.[1];
    const port=/public const int DevelopmentPort = (\d+);/.exec(source)?.[1];
    let url=host&&port?'ws://'+host+':'+port:'';
    let output=path.join(assetsRoot,'..','TrainingSettings','bees-training-settings.json');
    let replace=false;
    for(let i=0;i<argv.length;i++) {
        if(argv[i]==='--url'&&argv[i+1])url=argv[++i];
        else if(argv[i]==='--output'&&argv[i+1])output=path.resolve(argv[++i]);
        else if(argv[i]==='--replace')replace=true;
        else throw Error('Usage: node Training/bees_capture_training_settings.js [--url ws://host:port] [--output FILE] [--replace]');
    }
    if(fs.existsSync(output)&&!replace)throw Error('Snapshot already exists; use --replace only to intentionally refresh game settings.');
    if(!url)throw Error('Cannot resolve the configured development server; supply --url.');
    const snapshot=await capture(url,versionFor(assetsRoot));
    const bytes=Buffer.from(JSON.stringify(snapshot,null,2)+'\n');
    if(bytes.length>MAX_BYTES)throw Error('Captured settings exceed 8 MiB.');
    fs.mkdirSync(path.dirname(output),{recursive:true});
    const temporary=output+'.'+crypto.randomBytes(8).toString('hex')+'.tmp';
    try {
        fs.writeFileSync(temporary,bytes,{flag:'wx',mode:0o600});
        if(replace)fs.renameSync(temporary,output);
        else fs.linkSync(temporary,output);
    }finally{fs.rmSync(temporary,{force:true});}
    console.log('Captured version '+snapshot.settings_version+' global settings: '+output);
    console.log('SHA-256: '+crypto.createHash('sha256').update(bytes).digest('hex'));
}
if(require.main===module)main().catch(error=>{console.error(error.message);process.exitCode=1;});
module.exports={readSnapshot,validateSnapshot};
