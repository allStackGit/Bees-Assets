#!/usr/bin/env node
'use strict';

// Native-only Experiment Hub coordinator. This entrypoint deliberately never
// imports the Bees operator, Unity build, Bees queue, or training control plane.
const fs=require('node:fs');
const os=require('node:os');
const crypto=require('node:crypto');
const http=require('node:http');
const path=require('node:path');
const {spawn,spawnSync,execFile}=require('node:child_process');
const {promisify}=require('node:util');
const gzip=promisify(require('node:zlib').gzip);
const {ExperimentHub}=require('./experiment_hub_core');
const {JobExporter}=require('./experiment_hub_job_export');
const {curriculumOpponentControl}=require('./experiment_hub_curriculum_opponents');
const localServices=require('./experiment_hub_local_services');
const {BeesBridge}=require('./experiment_hub_bees_bridge');
const {route:hubRoute}=require('./experiment_hub_admin');
const {ReleaseStore,workerChangedPaths,workerActivationImpact}=
    require('./experiment_hub_releases');
const {createAgentServer,AGENT_HOST,AGENT_PORT,activeTailnetAddress}=
    require('./experiment_hub_agent_listener');

const HOST='127.0.0.1';
const PORT=7148;
const BODY_LIMIT=65536;
const SHA=/^[a-f0-9]{40}$/;
const VERSION_FILE='hub-software-activation.json';

// Snapshot the running source at process start, rather than showing a newer
// checkout while the old coordinator generation is still serving requests.
function activeHubVersion(root,checkout=path.resolve(__dirname,'..')) {
    function gitValue(args) {
        const result=spawnSync('git',args,{
            cwd:checkout,encoding:'utf8',timeout:3000,windowsHide:true,
        });
        return result.status===0?result.stdout.trim():null;
    }
    const sourceCommit=gitValue(['rev-parse','HEAD']);
    const commit=SHA.test(sourceCommit||'')?sourceCommit:null;
    const sourceDate=commit?gitValue(['show','-s','--format=%cI','HEAD']):null;
    let updatedAt=sourceDate&&Number.isFinite(Date.parse(sourceDate))?sourceDate:null;
    let timestampKind=updatedAt?'commit':null;
    try {
        const marker=path.join(root,VERSION_FILE);
        const stat=fs.lstatSync(marker);
        if(stat.isFile()&&!stat.isSymbolicLink()&&stat.size>0&&stat.size<1024) {
            const item=JSON.parse(fs.readFileSync(marker,'utf8'));
            if(item.source_commit===commit&&
                typeof item.activated_at==='string'&&
                Number.isFinite(Date.parse(item.activated_at))) {
                updatedAt=item.activated_at;
                timestampKind='activated';
            }
        }
    }catch(error) {
        if(error.code!=='ENOENT')
            console.warn('[hub-updates] Ignoring invalid Hub activation receipt: '+error.message);
    }
    return {source_commit:commit,updated_at:updatedAt,
        timestamp_kind:timestampKind,generation:crypto.randomUUID()};
}

function recordHubActivation(root,sourceCommit) {
    if(!SHA.test(sourceCommit||''))throw Error('Invalid activated Hub revision.');
    const marker=path.join(root,VERSION_FILE);
    const temporary=marker+'.'+crypto.randomUUID()+'.tmp';
    try {
        fs.writeFileSync(temporary,JSON.stringify({
            source_commit:sourceCommit,activated_at:new Date().toISOString(),
        })+'\n',{flag:'wx',mode:0o600});
        fs.renameSync(temporary,marker);
    }finally {try{fs.unlinkSync(temporary);}catch{}}
}

function dataRoot(arg,fsApi=fs) {
    if(typeof arg!=='string'||!path.isAbsolute(arg)||arg==='/'||
        path.basename(arg)==='.'||path.basename(arg)==='..')
        throw Error('Specify a dedicated absolute --data-root outside the checkout.');
    fsApi.mkdirSync(arg,{recursive:true,mode:0o700});
    const stat=fsApi.lstatSync(arg);
    if(!stat.isDirectory()||stat.isSymbolicLink()||
        (typeof process.getuid==='function'&&stat.uid!==process.getuid())||
        (stat.mode&0o077)!==0)
        throw Error('Hub data root must be a private directory owned by this user (mode 0700).');
    return fsApi.realpathSync(arg);
}

function renderPage(html,runtime={}) {
    // Reuse the production Hub markup/client, but never ship the embedded
    // legacy Bees browser controller or its Unity/Bees action buttons.
    const script='<script src="/experiment-hub-ui.js"></script>';
    const normalized=html.replace(/\r\n/g,'\n');
    const at=normalized.indexOf(script);
    if(at<0||normalized.indexOf(script,at+script.length)>=0||
        !normalized.slice(at+script.length).startsWith('\n<script>'))
        throw Error('Experiment Hub HTML script boundary changed; review before serving.');
    const versionAttributes=' data-generation="'+(runtime.generation||'')+
        '" data-commit="'+(runtime.source_commit||'')+
        '" data-frontend-revision="'+(runtime.frontend_revision||'')+'"';
    // Render the running version immediately. The browser poll enhances this
    // label but must not be required to make the build identity visible.
    const updated=runtime.updated_at&&Number.isFinite(Date.parse(runtime.updated_at))
        ?new Date(runtime.updated_at).toISOString().replace('T',' ').slice(0,16)+' UTC'
        :null;
    const versionLabel='Hub '+(runtime.source_commit?.slice(0,12)||'version unknown')+
        (updated
            ?runtime.timestamp_kind==='activated'
                ?' · Last updated: '+updated
                :' · Source committed: '+updated
            :' · Update time unavailable')+
        (runtime.frontend_source_commit&&
            runtime.frontend_source_commit!==runtime.source_commit
                ?' · UI '+runtime.frontend_source_commit.slice(0,12):'');
    const versionPanel='<div class="hub-version" id="hub-version-status"'+
        versionAttributes+' role="status">'+versionLabel+'</div>';
    const beesPanel='<div class="hub-standalone" id="hub-external-bees-controls">'+
        '<h3>Legacy Bees manager — optional bridge</h3>'+
        '<p class="muted">Legacy Bees runs remain owned by the original Bees Experiment Manager. Native Bees experiments use the Hub scheduler. '+
        'This panel never launches Bees jobs through the native scheduler.</p>'+
        (Number.isInteger(runtime.bees_bridge_port)
            ?'<p><a href="http://127.0.0.1:'+runtime.bees_bridge_port+'/" target="_blank" rel="noopener noreferrer">'+
                'Open full Bees experiments, training queue and evaluations</a></p>'
            :'')+
        '<p id="hub-external-bees-status" role="status">Checking Bees manager.</p>'+
        '<p id="hub-external-bees-details" class="muted"></p>'+
        '<div class="hub-controls">'+
        '<button id="hub-external-bees-refresh" type="button">Refresh Bees</button>'+
        '<button id="hub-external-bees-stop" type="button" disabled>Stop Bees training</button>'+
        '<button id="hub-external-bees-resume" type="button" disabled>Resume Bees</button>'+
        '<button id="hub-external-bees-new" type="button" disabled>New Bees run</button>'+
        '</div>'+
        '<div class="hub-controls">'+
        '<input id="hub-external-bees-import-manifest" type="text" placeholder="Windows absolute path to worker-build-manifest.json" '+
            'aria-label="Incoming Halifax Unity worker manifest path" style="max-width:660px">'+
        '<button id="hub-external-bees-import" type="button" disabled>Import and stage Halifax build</button>'+
        '</div>'+
        '<p id="hub-external-bees-operation" role="status"></p>'+
        '<div id="hub-external-bees-worker-summary" class="muted"></div>'+
        '</div>';
    const panel='<div class="hub-standalone" id="hub-local-service-controls">'+
        '<h3>Local service control</h3>'+
        '<p class="muted">Restart the coordinator or agent on this computer. '+
        'The controls require user systemd services; remote workers are not affected. '+
        'Coordinator restart requires all native jobs to be idle or reconciled. '+
        'Local agent restart checks only this machine when its installed enrollment identity is verified; '+
        'otherwise it conservatively checks all native jobs.</p>'+
        '<div class="hub-controls">'+
        '<button type="button" id="hub-local-restart-coordinator" disabled>Restart coordinator</button>'+
        '<button type="button" id="hub-local-restart-agent" disabled>Restart local agent</button>'+
        '<button type="button" id="hub-local-service-refresh">Refresh service status</button>'+
        '</div>'+
        '<p id="hub-local-service-message" class="hub-notice" role="status"></p>'+
        '<h4>TinyBrains distributed collectors</h4>'+
        '<p class="muted">Connect a fully installed, authenticated two-listener worker to the local TinyBrains learner. '+
        'Uses the canonical private rollout key; preserves all existing jobs and refuses to reconfigure an active learner.</p>'+
        '<div class="hub-controls">'+
        '<select id="hub-local-tinybrains-worker" aria-label="TinyBrains collector machine"></select>'+
        '<button type="button" id="hub-local-tinybrains-connect" disabled>Connect collector to Halifax learner</button>'+
        '</div>'+
        '<p id="hub-local-tinybrains-message" class="hub-notice" role="status"></p>'+
        '</div>';
    const evaluationPanel='<div class="hub-standalone" id="hub-evaluation-service-controls">'+
        '<h3>Independent evaluation services</h3>'+
        '<p class="muted">Manage the selected project’s installed independent evaluation services here. '+
        'Starting a timer schedules evaluations; Run now requests one immediate evaluation. '+
        'Stopping a timer does not stop training or interrupt a running evaluation.</p>'+
        '<div class="hub-controls">'+
        '<button type="button" id="hub-local-evaluator-setup" disabled>Set up TinyBrains evaluations</button>'+
        '<select id="hub-local-evaluator-mini-source" aria-label="Finished Batch 128 training run"></select>'+
        '<button type="button" id="hub-local-evaluator-mini-setup" disabled>Freeze Batch 128 Mini opponent</button>'+
        '<button type="button" id="hub-local-courier-evaluator-setup" disabled>Set up / refresh Courier evaluation</button>'+
        '</div>'+
        '<div class="hub-controls">'+
        '<select id="hub-local-evaluator-history-source" aria-label="Completed TinyBrains checkpoint for historical opponent"></select>'+
        '<button type="button" id="hub-local-evaluator-history-freeze" disabled>Freeze selected checkpoint for historical evaluation</button>'+
        '</div>'+
        '<div id="hub-local-evaluator-rows" class="hub-standalone"></div>'+
        '<p id="hub-local-evaluator-message" class="hub-notice" role="status"></p>'+
        '<div id="hub-local-evaluator-map-results" class="hub-standalone"></div>'+
        '<h4>Remote evaluator services</h4>'+
        '<p class="muted">Control only existing services verified by enrolled remote agents. '+
        'Operations are one-use; uncertain results require review, not automatic replay. '+
        'Host enrollment and initial service installation remain separate authorized steps.</p>'+
        '<div id="hub-remote-evaluator-rows" class="hub-standalone"></div>'+
        '<p id="hub-remote-evaluator-message" class="hub-notice" role="status"></p>'+
        '</div>';
    return normalized.slice(0,at+script.length)
        .replace(script,'<script src="/experiment-hub-ui.js?v='+
            runtime.frontend_revision+'"></script>')
        .replace('<html lang="en">',
            '<html lang="en" data-hub-default-project="tinybrains">')
        .replace('</style>',
            '#bees-controls,[data-hub-tab][data-project="bees"],'+
            '#hub-copy-bees-form,#hub-save-bees-draft{display:none!important}\n'+
            (runtime.bees_bridge_configured?'':'#hub-external-bees-controls{display:none!important}\n')+
            'html:not([data-hub-selected-project="tinybrains"]):not([data-hub-selected-project="courier"]) #hub-evaluation-service-controls{display:none!important}\n'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-setup,'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-mini-source,'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-mini-setup,'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-history-source,'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-history-freeze,'+
            'html:not([data-hub-selected-project="tinybrains"]) #hub-local-evaluator-map-results,'+
            'html:not([data-hub-selected-project="courier"]) #hub-local-courier-evaluator-setup{display:none!important}\n'+
            '.hub-version{font-size:12px;font-weight:700;line-height:1.5;'+
            'max-width:400px;overflow-wrap:anywhere;color:#333}\n</style>')
        .replace('</header>',versionPanel+'</header>')
        .replace('<h2>Machine inventory and resource admission</h2>',
            '<h2>Machine inventory and resource admission</h2>'+beesPanel+panel)
        .replace('<div id="hub-evaluations-library"></div>',
            '<div id="hub-evaluations-library"></div>'+evaluationPanel)
        +'\n<script src="/experiment-hub-services.js?v='+
            runtime.frontend_revision+'"></script>'+
            '\n<script src="/experiment-hub-bees.js?v='+
            runtime.frontend_revision+'"></script>'+
            '\n<script src="/experiment-hub-library.js?v='+
            runtime.frontend_revision+'"></script>\n</body>\n</html>\n';
}

// Browser assets have a separate, immutable revision from the native worker
// runtime. The coordinator serves one validated snapshot, swapped atomically
// after the authenticated release publisher fetches the Git commit. No source
// checkout update, service restart, or agent action is needed for this path.
const FRONTEND_ASSETS=Object.freeze({
    html:'experiments.html',
    ui:'experiment_hub_ui.js',
    servicesUi:'experiment_hub_local_services_ui.js',
    beesUi:'experiment_hub_bees_bridge_ui.js',
    libraryUi:'experiment_hub_tinybrains_library_ui.js',
    beakerIcon:'experiment_hub_beaker.svg',
});
function frontendSnapshot(runtime,commit=null,checkout=path.resolve(__dirname,'..')) {
    if(commit!==null&&!SHA.test(commit))throw Error('Invalid browser source commit.');
    const assets={};
    const hash=crypto.createHash('sha256');
    for(const [key,file] of Object.entries(FRONTEND_ASSETS)) {
        let value;
        if(commit===null)value=fs.readFileSync(path.join(__dirname,file),'utf8');
        else {
            const output=spawnSync('git',['show',commit+':Training/'+file],{
                cwd:checkout,encoding:'utf8',timeout:15000,maxBuffer:8*1024*1024,
                windowsHide:true,
            });
            if(output.error||output.status!==0)
                throw Error('Cannot load frontend '+file+' from fetched commit.');
            value=output.stdout;
        }
        if(!value||Buffer.byteLength(value)>8*1024*1024)
            throw Error('Frontend asset missing or unexpectedly large: '+file);
        assets[key]=value;
        hash.update(file+'\0').update(value);
    }
    const revision=hash.digest('hex');
    return {
        ...assets,
        html:renderPage(assets.html,{...runtime,frontend_revision:revision,
            frontend_source_commit:commit||runtime.source_commit}),
        revision,source_commit:commit||runtime.source_commit,
    };
}

function json(res,status,data) {
    const bytes=Buffer.from(JSON.stringify(data));
    res.writeHead(status,{
        'Content-Type':'application/json; charset=utf-8',
        'Content-Length':bytes.length,
        'Cache-Control':'no-store',
        'X-Content-Type-Options':'nosniff',
    });
    res.end(bytes);
}
// Native comparison data contains many repeated metric names and units.
// Compress the selected-run response off the coordinator event loop. Keep
// the ordinary JSON API contract, including clients without gzip support.
async function comparisonJson(req,res,status,data) {
    let bytes=Buffer.from(JSON.stringify(data));
    const acceptsGzip=String(req.headers['accept-encoding']||'').split(',').some(item=>{
        const [encoding,...parameters]=item.trim().toLowerCase().split(';');
        return encoding.trim()==='gzip'&&
            !parameters.some(parameter=>/^\s*q\s*=\s*0(?:\.0*)?\s*$/.test(parameter));
    });
    let compressed=false;
    if(acceptsGzip&&bytes.length>=256*1024) {
        try {
            const packed=await gzip(bytes,{level:1});
            if(packed.length<bytes.length) {
                bytes=packed;
                compressed=true;
            }
        }catch {
            // Compression is only a transport optimization.
        }
    }
    if(res.destroyed)return;
    res.writeHead(status,{
        'Content-Type':'application/json; charset=utf-8',
        'Content-Length':bytes.length,
        'Cache-Control':'no-store','Vary':'Accept-Encoding',
        'X-Content-Type-Options':'nosniff',
        ...(compressed?{'Content-Encoding':'gzip'}:{}),
    });
    res.end(bytes);
}
function sendFile(res,source,contentType) {
    const bytes=Buffer.from(source);
    res.writeHead(200,{
        'Content-Type':contentType,'Content-Length':bytes.length,
        'Cache-Control':'no-store','X-Content-Type-Options':'nosniff',
        'Content-Security-Policy':
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; "+
            "img-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
    });
    res.end(bytes);
}
async function readJson(req) {
    if(!/^application\/json(?:\s*;|$)/i.test(String(req.headers['content-type']||'')))
        throw Error('JSON requests only.');
    let length=0;
    const chunks=[];
    for await(const chunk of req) {
        length+=chunk.length;
        if(length>BODY_LIMIT) {
            const error=Error('Request body exceeds 64 KiB.');
            error.status=413;
            throw error;
        }
        chunks.push(chunk);
    }
    // UTF-8 code points may cross TCP chunk boundaries. Decode after
    // bounded reassembly, rejecting malformed bytes rather than altering
    // an operator's frozen JSON configuration.
    const raw=new TextDecoder('utf-8',{fatal:true}).decode(
        Buffer.concat(chunks,length));
    return JSON.parse(raw||'{}');
}

// Independent evaluators are owned by their systemd units rather than Hub
// training jobs. Never replace their mapped source or restart the coordinator
// while one of these one-shot services is still executing.
function independentEvaluatorActive() {
    if(process.platform!=='linux')return false;
    const result=spawnSync('systemctl',[
        '--user','list-units','--all','--type=service',
        '--state=active,activating','--no-legend','--no-pager','--plain',
        'bees-experiment-hub-*-evaluator-*.service',
    ],{encoding:'utf8',timeout:5000,maxBuffer:16384,windowsHide:true});
    if(result.error||result.status!==0) {
        console.error('[hub-updates] Cannot inspect independent evaluator services; deferring software activation.');
        return true;
    }
    return result.stdout.split(/\r?\n/).some(line=>
        /^\s*bees-experiment-hub-\S+-evaluator-\S+\.service\s/.test(line));
}
// Desktop actions are local Halifax operator tools, not native training jobs.
function beesDesktopAvailable() {
    const home=os.homedir();
    return process.platform==='linux'&&
        fs.existsSync('/usr/bin/konsole')&&fs.existsSync('/usr/bin/systemd-run')&&
        fs.existsSync('/usr/bin/python3')&&
        fs.existsSync(path.join(home,'ai/projects/bees-unity/Assets/.git'))&&
        fs.existsSync(path.join(home,'ai/experiments/experiment-hub-native-halifax'))&&
        fs.existsSync(path.join(__dirname,'experiment_hub_bees_desktop.py'));
}
// A user systemd manager is shared by local and remote login sessions.
// Its imported DISPLAY/XAUTHORITY may belong to the last remote login.
// Resolve the physical seat's active session for every desktop launch.
function beesLocalDesktopEnvironment() {
    const uid=process.getuid();
    function loginctl(args) {
        const result=spawnSync('/usr/bin/loginctl',args,{
            encoding:'utf8',timeout:5000,maxBuffer:16384,
        });
        if(result.error||result.status!==0)
            throw Error('Unable to inspect the active local graphical session.');
        return result.stdout.trim();
    }
    const session=loginctl(['show-seat','seat0','--property=ActiveSession','--value']);
    if(!/^[A-Za-z0-9_-]+$/.test(session))
        throw Error('No active local seat0 session. Sign in to the Halifax desktop first.');
    // loginctl documents repeated --property arguments, not a single
    // comma-separated property name. Read empty values explicitly as well.
    const fields=['User','Active','Remote','Seat','Type','Display'];
    const properties=Object.fromEntries(loginctl(['show-session',session,'--all',
        ...fields.map(key=>'--property='+key)]).split('\n')
        .filter(line=>line.includes('='))
        .map(line=>[line.slice(0,line.indexOf('=')),line.slice(line.indexOf('=')+1)]));
    if(properties.User!==String(uid)||properties.Active!=='yes'||
        properties.Remote!=='no'||properties.Seat!=='seat0'||
        !['wayland','x11'].includes(properties.Type))
        throw Error('Local desktop session '+session+' rejected (expected UID '+uid+
            '; '+fields.map(key=>key+'='+JSON.stringify(properties[key]??'(missing)')).join(', ')+
            '). The active local session must belong to this user.');

    const runtime='/run/user/'+uid;
    const keys=['DISPLAY','WAYLAND_DISPLAY','XAUTHORITY','XDG_SESSION_TYPE',
        'XDG_SESSION_ID','XDG_RUNTIME_DIR','DBUS_SESSION_BUS_ADDRESS','QT_QPA_PLATFORM'];
    function ownedSocket(file) {
        try {
            const stat=fs.statSync(file);
            return stat.uid===uid&&stat.isSocket();
        }catch{return false;}
    }
    // Plasma's shell is a long-lived client that has already connected to
    // the actual display. Unlike the compositor's initial /proc environment,
    // its inherited environment includes the Wayland socket name and Xauthority.
    const candidates=new Map();
    for(const pid of fs.readdirSync('/proc')) {
        if(!/^\d+$/.test(pid))continue;
        try {
            const proc='/proc/'+pid;
            if(fs.statSync(proc).uid!==uid||
                fs.readFileSync(proc+'/comm','utf8').trim()!=='plasmashell')
                continue;
            const env=Object.fromEntries(fs.readFileSync(proc+'/environ','utf8')
                .split('\0').filter(item=>item.includes('='))
                .map(item=>[item.slice(0,item.indexOf('=')),item.slice(item.indexOf('=')+1)]));
            if(env.XDG_SESSION_TYPE!==properties.Type||
                (env.XDG_SESSION_ID&&env.XDG_SESSION_ID!==session)||
                env.XDG_RUNTIME_DIR!==runtime)continue;
            if(properties.Type==='wayland') {
                if(!/^wayland-[0-9]+$/.test(env.WAYLAND_DISPLAY||'')||
                    !ownedSocket(path.join(runtime,env.WAYLAND_DISPLAY)))continue;
            }else {
                if(!/^:\d+(?:\.\d+)?$/.test(env.DISPLAY||'')||
                    !properties.Display||
                    env.DISPLAY.replace(/\.\d+$/,'')!==properties.Display.replace(/\.\d+$/,''))continue;
            }
            if(env.DISPLAY&&!/^:\d+(?:\.\d+)?$/.test(env.DISPLAY))continue;
            // If Xwayland/X11 is available, Unity may need the current
            // session's actual authorization file, not ~/.Xauthority.
            if(env.XAUTHORITY) {
                if(!path.isAbsolute(env.XAUTHORITY))continue;
                const auth=fs.statSync(env.XAUTHORITY);
                if(!auth.isFile()||auth.uid!==uid)continue;
                fs.accessSync(env.XAUTHORITY,fs.constants.R_OK);
            }
            if(properties.Type==='x11'&&!env.XAUTHORITY)continue;
            const selected={};
            for(const key of ['DISPLAY','WAYLAND_DISPLAY','XAUTHORITY','QT_QPA_PLATFORM'])
                if(env[key]&& !/[\r\n\0]/.test(env[key]))selected[key]=env[key];
            if(properties.Type==='x11')delete selected.WAYLAND_DISPLAY;
            selected.XDG_SESSION_TYPE=properties.Type;
            selected.XDG_SESSION_ID=session;
            selected.XDG_RUNTIME_DIR=runtime;
            selected.DBUS_SESSION_BUS_ADDRESS='unix:path='+runtime+'/bus';
            // Do not accept an arbitrary remote session when more than one
            // distinct display environment matches. Equal candidates are OK.
            candidates.set(JSON.stringify(selected),selected);
        }catch{
            // A process can exit while /proc is being inspected.
        }
    }
    if(candidates.size!==1||!ownedSocket(runtime+'/bus'))
        throw Error('Cannot identify one usable KDE display for active local session '+session+
            '. Ensure Plasma is running on the physical desktop.');
    const selected=candidates.values().next().value;
    // Clear absent variables too: otherwise the transient unit would inherit
    // stale X11 or Wayland values from the global user manager.
    const args=keys.flatMap(key=>['-u',key]);
    for(const [key,value] of Object.entries(selected))args.push(key+'='+value);
    return {args,session,type:properties.Type,display:selected.WAYLAND_DISPLAY||selected.DISPLAY};
}

function beesDesktopRoot() {
    return path.join(os.homedir(),'ai/experiments/experiment-hub-native-halifax');
}

async function beesObservationCheckpoints() {
    if(!beesDesktopAvailable())return {checkpoints:[]};
    const {stdout}=await promisify(execFile)('/usr/bin/python3',[
        path.join(__dirname,'experiment_hub_bees_desktop.py'),'list-checkpoints',
        '--root',beesDesktopRoot(),
    ],{encoding:'utf8',timeout:5000,maxBuffer:65536});
    return JSON.parse(stdout);
}

function validObserveCheckpoint(row) {
    return row&&typeof row==='object'&&!Array.isArray(row)&&
        Object.keys(row).sort().join(',')==='completed_stage,job_id,model_sha256,step'&&
        typeof row.job_id==='string'&&/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(row.job_id)&&
        Number.isSafeInteger(row.completed_stage)&&row.completed_stage>=1&&row.completed_stage<=64&&
        Number.isSafeInteger(row.step)&&row.step>=0&&
        typeof row.model_sha256==='string'&&/^[a-f0-9]{64}$/.test(row.model_sha256);
}

function validBeesDesktopRequest(operation,body) {
    if(!body||typeof body!=='object'||Array.isArray(body)||body.confirm_action!==true)
        return false;
    const keys=Object.keys(body);
    if(operation==='rebuild')return keys.length===1;
    return operation==='observe'&&keys.every(key=>
        key==='confirm_action'||
        (key==='action_mode'&&['stochastic','deterministic'].includes(body.action_mode))||
        (key==='checkpoint'&&validObserveCheckpoint(body.checkpoint))||
        (key==='opponent_checkpoint'&&(body.opponent_checkpoint===null||
            validObserveCheckpoint(body.opponent_checkpoint))));
}

function launchBeesDesktop(operation,body,releases) {
    if(!validBeesDesktopRequest(operation,body))
        throw Error('Confirm the requested local desktop operation with valid checkpoints.');
    if(!beesDesktopAvailable())
        throw Error('Bees desktop operations require the configured Halifax Linux/Konsole installation.');
    const graphical=beesLocalDesktopEnvironment();
    const args=['/usr/bin/konsole','--nofork'];
    if(operation==='observe')args.push('--hold');
    args.push('-e');
    if(operation==='rebuild') {
        // Konsole closes normally when its child exits. Keep failed rebuilds
        // visible until acknowledged, passing the command as positional
        // arguments rather than interpolating paths or branch names in shell code.
        args.push('/bin/bash','-c',
            '"$@"; status=$?; if [ "$status" -ne 0 ]; then '+
            'printf "\\nRebuild failed (exit %s). Press Enter to close. " "$status"; '+
            'read -r ignored; fi; exit "$status"',
            'bees-rebuild');
    }
    args.push('/usr/bin/python3',path.join(__dirname,'experiment_hub_bees_desktop.py'),operation);
    if(operation==='observe') {
        args.push('--root',beesDesktopRoot(),'--action-mode',body.action_mode||'stochastic');
        if(body.checkpoint)args.push('--checkpoint',JSON.stringify(body.checkpoint));
        if(Object.hasOwn(body,'opponent_checkpoint'))
            args.push('--opponent-checkpoint',JSON.stringify(body.opponent_checkpoint));
    }else {
        const branch=releases?.sources?.worker?.branch;
        if(typeof branch!=='string'||!/^[A-Za-z0-9._/-]{1,128}$/.test(branch)||
            branch.includes('..')||branch.startsWith('-'))
            throw Error('No approved worker release branch is configured.');
        args.push('--branch',branch,'--node',process.execPath);
    }
    // One independent transient user service prevents overlapping desktop
    // operations and keeps the terminal outside the coordinator lifecycle.
    // The terminal can prompt for sudo without storing credentials in the Hub.
    const result=spawnSync('/usr/bin/systemd-run',[
        '--user','--collect','--unit=bees-experiment-hub-desktop',
        '--service-type=exec','--quiet','--','/usr/bin/env',...graphical.args,...args,
    ],{encoding:'utf8',timeout:10000,maxBuffer:8192});
    if(result.error||result.status!==0)
        throw Error('Could not launch desktop operation. Close any previous Bees operation terminal. '+
            String(result.stderr||result.error?.message||'').trim().slice(0,500));
    return {requested:true,operation,
        message:'Terminal launch requested for local '+graphical.type+' session '+
            graphical.session+' ('+graphical.display+'). '+
            (operation==='rebuild'
                ?'The terminal closes automatically on success and stays open on failure.'
                :'Follow its output; close it when finished.')};
}

function createAdminServer(hub,{frontend,dataRoot,releases=null,runtime=null,
    beesBridge=new BeesBridge(null),localOperations={active:0,activating:false}}={}) {
    const exporter=new JobExporter(dataRoot,hub);
    return http.createServer(async(req,res)=>{
        const host=req.headers.host,origin=req.headers.origin;
        const expected=['127.0.0.1:'+PORT,'localhost:'+PORT];
        if(!expected.includes(host)||
            (origin&&!expected.some(x=>origin==='http://'+x))||
            (req.headers['sec-fetch-site']&&
                !['same-origin','none'].includes(req.headers['sec-fetch-site'])))
            return json(res,403,{error:'Local administrator dashboard only.'});
        // Count every in-flight administration response, including asynchronous
        // status reads, before automatic release activation can tear it down.
        if(localOperations.activating) {
            res.setHeader('Retry-After','2');
            return json(res,503,{error:'Coordinator software activation in progress; retry after reconnect.'});
        }
        localOperations.active++;
        let released=false;
        const finish=()=>{
            if(released)return;
            released=true;
            localOperations.active--;
        };
        res.once('finish',finish);
        res.once('close',finish);
        try {
            const url=new URL(req.url,'http://localhost');
            const route=url.pathname;
            const requestedVersion=url.searchParams.get('v');
            const assets=requestedVersion&&frontend.snapshots.get(requestedVersion)||
                frontend.current;
            if(req.method==='GET'&&route==='/')
                return sendFile(res,frontend.current.html,'text/html; charset=utf-8');
            if(req.method==='GET'&&route==='/experiment-hub-beaker.svg')
                return sendFile(res,assets.beakerIcon,'image/svg+xml');
            if(req.method==='GET'&&route==='/experiment-hub-ui.js')
                return sendFile(res,assets.ui,'text/javascript; charset=utf-8');
            if(req.method==='GET'&&route==='/experiment-hub-services.js')
                return sendFile(res,assets.servicesUi,'text/javascript; charset=utf-8');
            if(req.method==='GET'&&route==='/experiment-hub-bees.js')
                return sendFile(res,assets.beesUi,'text/javascript; charset=utf-8');
            if(req.method==='GET'&&route==='/experiment-hub-library.js')
                return sendFile(res,assets.libraryUi,'text/javascript; charset=utf-8');
            if(req.method==='GET'&&['/api/hub/bees-worker/linux','/api/hub/bees-worker/windows'].includes(route)) {
                const ip=activeTailnetAddress(process.env.EXPERIMENT_HUB_AGENT_TAILNET_IP);
                const windows=route.endsWith('/windows');
                const file=windows?'experiment_hub_worker_install.cmd':'experiment_hub_worker_install.sh';
                const source=fs.readFileSync(path.join(__dirname,file),'utf8');
                const replacements=windows?
                    [["[switch]$Bees,","[switch]$Bees=$true,"],["'100.97.43.98'","'"+ip+"'"]]:
                    [['BOOT_PROJECTS=""','BOOT_PROJECTS="bees"'],['HUB_IP="100.97.43.98"','HUB_IP="'+ip+'"']];
                let script=source;
                for(const [before,after] of replacements) {
                    if(script.split(before).length!==2)throw Error('Worker installer template does not match this coordinator.');
                    script=script.replace(before,after);
                }
                const data=Buffer.from(script,'utf8');
                res.writeHead(200,{'Content-Type':'application/octet-stream',
                    'Content-Disposition':'attachment; filename="bees-worker.'+(windows?'cmd':'sh')+'"',
                    'Content-Length':data.length,'Cache-Control':'no-store','X-Content-Type-Options':'nosniff'});
                return res.end(data);
            }
            if(req.method==='GET'&&route==='/api/hub/software/version') {
                const candidate=releases?.workerSourceCommit||
                    releases?.latest?.worker?.source_commit;
                const checkout=releases?.localVersions?.worker||runtime?.source_commit;
                const activated=releases?.bootVersions?.worker||runtime?.source_commit;
                const sourcePending=SHA.test(candidate||'')&&
                    (candidate!==checkout||candidate!==activated);
                return json(res,200,{
                    ...runtime,
                    bees_desktop_actions:beesDesktopAvailable(),
                    bees_observe_checkpoints:true,
                    bees_observe_network_pair:true,
                    checkout_commit:checkout||null,
                    activated_source_commit:activated||null,
                    latest_source_commit:candidate||null,
                    pending_source_commit:sourcePending?candidate:null,
                    release_error:releases?.failures?.worker||null,
                    frontend_revision:frontend.current.revision,
                    frontend_commit:frontend.current.source_commit,
                    pending_commit:frontend.backendPending&&SHA.test(candidate||'')&&
                        candidate!==runtime?.source_commit?candidate:null,
                    pending_agent_commit:frontend.agentPending&&SHA.test(candidate||'')&&
                        candidate!==runtime?.source_commit?candidate:null,
                    activation_reason:frontend.backendPending||frontend.agentPending||sourcePending
                        ?frontend.activationReason||'Safe activation is pending the next release check.'
                        :null,
                });
            }
            if(req.method==='GET'&&route==='/api/hub/software/releases')
                return json(res,200,{
                    components:Object.fromEntries(Object.entries(releases?.latest||{})
                        .map(([name,entry])=>[name,{
                            ...entry,
                            activation_ready:entry.source_commit===releases.bootVersions[name],
                        }])),
                    sources:Object.fromEntries(Object.entries(releases?.sources||{})
                        .map(([name,source])=>[name,{
                            branch:source.branch,
                            checkout_commit:releases.localVersions[name]||null,
                            activated_commit:releases.bootVersions[name]||null,
                            latest_commit:releases.latest[name]?.source_commit||null,
                        }])),
                    bootstrap_worker:releases?.manifest([],null,true).worker||null,
                    bees_platforms:releases?.beesPublication?.entries||{},
                    errors:releases?.failures||{},
                    machine_update_policies:hub.state.machine_update_policies||{},
                });
            if(req.method==='GET'&&route==='/api/hub/desktop/observe-checkpoints')
                return json(res,200,await beesObservationCheckpoints());
            if(req.method==='POST'&&['/api/hub/desktop/observe','/api/hub/desktop/rebuild'].includes(route))
                return json(res,202,launchBeesDesktop(route.split('/').pop(),await readJson(req),releases));
            if(req.method==='GET'&&route==='/api/hub/local-services')
                return json(res,200,await localServices.status(hub));
            if(req.method==='GET'&&route==='/api/hub/local-services/evaluator-maps')
                return json(res,200,localServices.evaluatorMapReport(
                    hub,url.searchParams.get('id')));
            if(req.method==='POST'&&route==='/api/hub/local-services/restart') {
                const body=await readJson(req);
                if(body.confirm_restart!==true)
                    return json(res,400,{error:'Explicit restart confirmation required.'});
                const request=await localServices.scheduleRestart(body.service,hub,res);
                return json(res,202,request);
            }
            if(req.method==='POST'&&route==='/api/hub/local-services/tinybrains-collectors') {
                const result=await localServices.configureTinyBrainsCollectors(hub,await readJson(req));
                const requested=await localServices.scheduleRestart('agent',hub,res);
                return json(res,202,{...result,restart_requested:requested.requested});
            }
            if(req.method==='POST'&&route==='/api/hub/local-services/evaluators') {
                // The server-wide request lease also protects long-running
                // immutable-model export and service installation.
                const body=await readJson(req);
                if(body.confirm_action!==true)
                    return json(res,400,{error:'Explicit evaluator confirmation required.'});
                return json(res,200,await localServices.evaluatorAction(hub,body));
            }
            if(req.method==='POST'&&route==='/api/hub/local-services/remote-evaluator') {
                return json(res,202,hub.queueEvaluatorAction(await readJson(req)));
            }
            if(req.method==='POST'&&route==='/api/hub/local-services/remote-evaluator/reconcile') {
                return json(res,200,hub.reconcileEvaluatorAction(await readJson(req)));
            }
            if(route==='/api/hub/curriculum-opponents'&&['GET','POST'].includes(req.method))
                return json(res,200,curriculumOpponentControl(hub,dataRoot,req.method==='POST'
                    ?await readJson(req):{job_id:url.searchParams.get('job_id')},req.method==='POST'));
            if(req.method==='POST'&&route==='/api/hub/exports')
                return json(res,202,exporter.start(await readJson(req)));
            const statusRoute=/^\/api\/hub\/exports\/([0-9a-f-]{36})$/.exec(route);
            if(req.method==='GET'&&statusRoute)
                return json(res,200,exporter.status(statusRoute[1]));
            const partRoute=/^\/api\/hub\/exports\/([0-9a-f-]{36})\/part\/([1-9][0-9]*)$/.exec(route);
            if(req.method==='GET'&&partRoute)
                return exporter.download(partRoute[1],Number(partRoute[2]),res);
            if(req.method==='GET'&&route==='/api/hub/bees/bridge') {
                await beesBridge.refresh();
                return json(res,200,beesBridge.status());
            }
            if(req.method==='GET'&&route==='/api/hub/bees/workers')
                return beesBridge.port
                    ?json(res,200,await beesBridge.forward('GET',route))
                    :json(res,200,{workers:[],run_id:null});
            if(req.method==='GET'&&route==='/api/hub/bees/control')
                return beesBridge.port
                    ?json(res,200,await beesBridge.forward('GET',route))
                    :json(res,200,{run_id:null,training_enabled:false,
                        env_args:[],pending_release:false,experiment_owned:false,
                        queue_armed:false,initial_build_required:true,
                        operator_operation:null});
            if(req.method==='GET'&&route==='/api/hub/progress'&&
                url.searchParams.get('project_id')==='bees'&&beesBridge.port)
                return json(res,200,await beesBridge.forward('GET',
                    '/api/hub/progress?project_id=bees'));
            if(req.method==='POST'&&/^\/api\/hub\/bees\/(start|stop|build|update-workers|import-workers)$/.test(route)) {
                const value=await readJson(req);
                const result=await beesBridge.forward('POST',route,value);
                return json(res,202,result);
            }
            if(!route.startsWith('/api/hub/')||
                route.startsWith('/api/hub/bees/'))
                return json(res,404,{error:'Not available in native-only coordinator.'});
            const value=req.method==='POST'?await readJson(req):null;
            const result=hubRoute(hub,req.method,route,url.searchParams,value,
                route==='/api/hub/state'?beesBridge.snapshot():null);
            if(result&&req.method==='GET'&&route==='/api/hub/progress'&&
                url.searchParams.get('scope')==='selected'&&
                ['bees_native','bees_rollout'].includes(url.searchParams.get('project_id')))
                return await comparisonJson(req,res,result.status,result.data);
            return result
                ?json(res,result.status,result.data)
                :json(res,404,{error:'Unknown Hub API route.'});
        }catch(error) {
            return json(res,[400,401,403,404,409,413,502,503,504].includes(error.status)
                ?error.status:400,{error:String(error.message||error)});
        }
    });
}

async function main(argv=process.argv.slice(2)) {
    if(argv.length===1&&argv[0]==='--help') {
        console.log('Usage: node Training/experiment_hub_standalone.js --data-root /absolute/private/hub-data');
        return;
    }
    if(argv.length!==2||argv[0]!=='--data-root')
        throw Error('Specify --data-root /absolute/private/hub-data.');
    process.umask(0o077);
    // The optional private-network interface is never inferred or wildcard-bound.
    const tailnet=process.env.EXPERIMENT_HUB_AGENT_TAILNET_IP
        ?activeTailnetAddress(process.env.EXPERIMENT_HUB_AGENT_TAILNET_IP):null;
    const root=dataRoot(argv[1]);
    const registry=path.join(root,'hub-v1.json');
    const existed=fs.existsSync(registry);
    const hub=new ExperimentHub(root);
    // Fresh native-only deployments start with supported native project
    // definitions. These do not install runners or authorize execution.
    if(!existed) {
        hub.addProject({id:'tinybrains',name:'TinyBrains Ants-MAPOCA'});
        hub.addProject({id:'courier',name:'Courier Ants'});
    }
    if(!hub.state.projects.some(item=>item.id==='bees_native'))
        hub.addProject({
            id:'bees_native',name:'Bees Unity (native training)',
            description:'Independent, Hub-leased Unity MA-POCA jobs on enrolled Linux workers',
        });
    const beesBridge=new BeesBridge(process.env.EXPERIMENT_HUB_BEES_BRIDGE_PORT||null);
    const runtime={...activeHubVersion(root),bees_bridge_configured:!!beesBridge.port,
        bees_bridge_port:beesBridge.port};
    const initialFrontend=frontendSnapshot(runtime);
    const frontend={current:initialFrontend,checkedSource:runtime.source_commit,
        backendPending:false,agentPending:false,snapshots:new Map([
            [initialFrontend.revision,initialFrontend]])};
    const releases=new ReleaseStore(root);
    // Shared with the administrator API: release activation and long-lived
    // evaluator setup are mutually exclusive on this coordinator process.
    const localOperations={active:0,activating:false};
    const admin=createAdminServer(hub,{frontend,dataRoot:root,releases,
        runtime,localOperations,beesBridge});
    const worker=createAgentServer(()=>hub,AGENT_HOST,releases);
    const remoteWorker=tailnet?createAgentServer(()=>hub,tailnet,releases,root):null;
    async function listen(server,port,host) {
        await new Promise((resolve,reject)=>{
            server.once('error',reject);
            server.listen(port,host,resolve);
        });
    }
    try {
        await listen(admin,PORT,HOST);
        await listen(worker,AGENT_PORT,AGENT_HOST);
        if(remoteWorker)await listen(remoteWorker,AGENT_PORT,tailnet);
    }catch(error) {
        if(admin.listening)admin.close();
        if(worker.listening)worker.close();
        if(remoteWorker?.listening)remoteWorker.close();
        throw error;
    }
    // Private GitHub credentials stay on Halifax. Workers receive the
    // deployable running release while incompatible future revisions wait.
    // Control-plane-only changes do not require a native-job idle boundary.
    let closing=false,releaseBusy=false,followupTimer=null;
    let observedReleaseSignature=null;
    async function releaseCycle() {
        if(closing||releaseBusy)return;
        releaseBusy=true;
        let deferredForLocalOperations=false;
        try {
            await releases.refresh();
            if(tailnet)await releases.refreshBees(hub);
            const candidate=releases.workerSourceCommit||
                releases.latest.worker?.source_commit;
            const publishedImpact=workerActivationImpact(candidate&&
                candidate!==runtime.source_commit
                ?await workerChangedPaths(releases.sources.worker.path,
                    runtime.source_commit,candidate):[]);
            frontend.backendPending=publishedImpact.coordinator;
            const agentBase=releases.bootVersions.worker||runtime.source_commit;
            frontend.agentPending=workerActivationImpact(candidate&&
                candidate!==agentBase
                ?await workerChangedPaths(releases.sources.worker.path,agentBase,candidate)
                :[]).agent;
            frontend.activationReason=null;
            // Browser-only assets are safe to hot-swap. Keep old compatible
            // pages while a matching backend or agent generation is pending;
            // exposing newer controls against old APIs breaks evaluation UI.
            const newest=releases.frontendSourceCommit;
            if(newest&&!frontend.backendPending&&!frontend.agentPending&&
                newest!==frontend.checkedSource) {
                try {
                    const next=frontendSnapshot(runtime,newest,releases.sources.worker.path);
                    frontend.checkedSource=newest;
                    if(next.revision!==frontend.current.revision) {
                        frontend.snapshots.set(next.revision,next);
                        // Keep old HTML and its JavaScript paired while a
                        // browser loads across a frontend-version boundary.
                        while(frontend.snapshots.size>8)
                            frontend.snapshots.delete(frontend.snapshots.keys().next().value);
                        frontend.current=next;
                        console.log('[hub-updates] Browser UI activated at '+newest.slice(0,12));
                    }
                }catch(error) {
                    console.error('[hub-updates] Frontend activation: '+
                        String(error.message||error));
                }
            }
            // An active development branch can receive many commits within
            // minutes. Publish immutable archives and hot-swap frontend-only
            // assets immediately, but only activate process-code changes
            // after the requested release set has remained identical across
            // two publisher polls. This coalesces back-to-back commits into
            // one coordinated activation instead of repeated disconnects.
            const simulationSourcePending=Object.entries(releases.latest)
                .some(([name,entry])=>name!=='worker'&&
                    entry.source_commit!==releases.bootVersions[name]);
            const signature=JSON.stringify({
                worker:candidate||null,
                components:Object.entries(releases.latest)
                    .sort(([a],[b])=>a.localeCompare(b))
                    .map(([name,entry])=>[name,entry.version]),
            });
            if(signature!==observedReleaseSignature) {
                observedReleaseSignature=signature;
                const checkoutPending=candidate&&
                    candidate!==releases.localVersions.worker;
                if(frontend.backendPending||frontend.agentPending||
                    checkoutPending||simulationSourcePending) {
                    frontend.activationReason='Waiting for a stable software release revision before activating.';
                    // Coalesce consecutive commits, without an unnecessary
                    // two-minute wait once the release has settled.
                    if(followupTimer)clearTimeout(followupTimer);
                    followupTimer=setTimeout(()=>{
                        followupTimer=null;
                        void releaseCycle();
                    },20000);
                }
                return;
            }
            const outstanding=hub.state.jobs.filter(job=>job.dispatch_id&&
                !job.capacity_released_at&&
                !['finished','failed','stopped','cancelled'].includes(job.status));
            const active=outstanding.length>0;
            const operatorOverride=active&&Object.values(
                hub.state.machine_update_policies||{}).includes('override');
            // A verified Halifax user-systemd agent can be restarted while
            // separately OS-owned remote training continues. Remote worker
            // state and reservations survive coordinator generations; they
            // reauthenticate and reconcile after reconnect. Do not require
            // the user to stop an unrelated Exeter job for local updates.
            // Fail closed if local service identity is uncertain, automation
            // is armed, or ANY dispatched claim belongs to the local agent.
            const agentActivity=active
                ?await localServices.restartActivity(hub,'agent'):null;
            const remotelyOwned=active&&agentActivity?.scope==='local'&&
                agentActivity.machine_id&&agentActivity.count===0&&
                outstanding.every(job=>job.assigned_machine_id&&
                    job.assigned_machine_id!==agentActivity.machine_id);
            const localSafe=remotelyOwned&&
                (!hub.automation.enabled||hub.state.automation_restart);
            // A coordinator-only release changes neither the agent nor
            // executable simulation source. Native jobs and independent
            // evaluators retain their existing OS-owned runtimes.
            const controlPlaneOnly=Boolean(candidate)&&!publishedImpact.worker&&
                !frontend.agentPending&&!simulationSourcePending;
            const controlPlaneSafe=controlPlaneOnly&&
                (!hub.automation.enabled||hub.state.automation_restart);
            const override=operatorOverride||localSafe||controlPlaneSafe;
            if(active&&!override) {
                frontend.activationReason='Activation blocked by '+outstanding.length+
                    ' dispatched job record(s) requiring native-owner reconciliation: '+
                    outstanding.slice(0,3).map(job=>job.id.slice(0,8)+
                        ' ('+job.status+')').join(', ')+
                    (outstanding.length>3?', …':'')+
                    '. A job may be unverified even when no trainer is running.'+
                    (agentActivity?.scope==='all'
                        ?' Local agent identity was not verified.'
                        :agentActivity?.count
                            ?' At least one job belongs to the local agent.'
                            :'');
                return;
            }
            // An ordinary idle update still honors the separate CPU queue
            // restart re-arm authorization. An explicit mid-job software
            // override may pause automation, never stop native workloads.
            if(!override&&hub.automation.enabled&&!hub.state.automation_restart) {
                frontend.activationReason='Activation blocked by armed native queue automation; disarm or reconcile automation.';
                return;
            }
            if(!controlPlaneOnly&&(hub.snapshot().reservations.some(lease=>lease.evaluator_owner==='bees-local'&&
                ['offered','acknowledged'].includes(lease.status))||independentEvaluatorActive())) {
                frontend.activationReason='Activation deferred while an independent evaluator service is executing (no training job is required).';
                return;
            }
            // Refreshing archives is safe during setup, but changing the live
            // checkout or restarting services is not. Serialise activation
            // with every local evaluator administration request.
            if(localOperations.active>0) {
                frontend.activationReason='Activation deferred while local administration is in progress.';
                if(frontend.backendPending||frontend.agentPending||simulationSourcePending||
                    (candidate&&candidate!==releases.bootVersions.worker)) {
                    // Let existing requests and evaluator reconciliation finish,
                    // but do not let another automatic reconciliation seize
                    // the idle boundary before the pending release can activate.
                    deferredForLocalOperations=true;
                    if(!localOperations.activationWaiting&&!followupTimer)
                        followupTimer=setTimeout(()=>{
                            followupTimer=null;
                            void releaseCycle();
                        },20000);
                    localOperations.activationWaiting=true;
                }
                return;
            }
            localOperations.activating=true;
            hub.softwareMaintenance=true;
            const result=await releases.applyLocalWhenIdle(hub,override,localSafe);
            // Compare with the running coordinator's commit, not merely
            // against the previous release. If an earlier restart failed,
            // the same unloaded code still needs activation.
            const installedWorker=releases.localVersions.worker;
            if(candidate&&installedWorker!==candidate) {
                frontend.activationReason='Source activation failed: '+
                    (releases.failures.worker||
                     'the local worker checkout has not advanced to the approved revision.');
                return;
            }
            const impact=workerActivationImpact(installedWorker&&
                installedWorker!==runtime.source_commit
                ?await workerChangedPaths(releases.sources.worker.path,
                    runtime.source_commit,installedWorker):[]);
            const pendingSimulations=Object.entries(releases.latest)
                .filter(([name,entry])=>name!=='worker'&&
                    entry.source_commit!==releases.bootVersions[name]&&
                    releases.localVersions[name]===entry.source_commit)
                .map(([name])=>name);
            const agentNeedsRestart=impact.agent||pendingSimulations.length>0;
            const coordinatorNeedsRestart=impact.coordinator;
            if(!agentNeedsRestart&&!coordinatorNeedsRestart) {
                // Frontend assets were activated separately; no native
                // process needs to be touched.
                if(installedWorker)releases.bootVersions.worker=installedWorker;
                return;
            }
            if(active&&agentNeedsRestart) {
                // The global Hub ledger includes jobs owned by other machines.
                // A remote Exeter trainer is OS-owned and does not depend on
                // Halifax's local agent process. Only the verified local agent
                // ownership scope can block its restart; if the enrolled
                // systemd identity is uncertain, restartActivity deliberately
                // falls back to all busy machines.
                const localActivity=await localServices.restartActivity(hub,'agent');
                if(localActivity.count) {
                    frontend.activationReason='Agent update deferred: '+
                        localActivity.count+' native job(s) within the '+
                        (localActivity.scope==='local'?'Halifax':'unverified')+
                        ' agent ownership scope require an idle boundary.';
                    return;
                }
                console.log('[hub-updates] Mid-job override: restarting idle local agent while remote native services retain ownership.');
            }
            if(result.changed.length)
                console.log('[hub-updates] Local fast-forwarded software: '+
                    result.changed.join(', '));
            if(agentNeedsRestart) {
                const service='bees-experiment-hub-agent.service';
                // A failed agent may have exhausted systemd's StartLimitBurst.
                // An installed, enabled agent must recover on the next good
                // idle release even if it is no longer active.
                const enabled=spawnSync('systemctl',
                    ['--user','is-enabled','--quiet',service],
                    {timeout:5000,windowsHide:true});
                if(enabled.status===0) {
                    const reset=spawnSync('systemctl',
                        ['--user','reset-failed',service],
                        {timeout:5000,windowsHide:true});
                    if(reset.status!==0)
                        throw Error('Learner source activated but agent failure state could not be reset.');
                    const restart=spawnSync('systemctl',
                        ['--user','restart',service],
                        {timeout:60000,windowsHide:true});
                    if(restart.status!==0)
                        throw Error('Learner source activated but local agent restart failed.');
                }else {
                    console.log('[hub-updates] Agent activation skipped: local service is not enabled.');
                }
            }
            for(const name of pendingSimulations)
                releases.bootVersions[name]=releases.localVersions[name];
            if(!coordinatorNeedsRestart) {
                // No coordinator modules changed. The authenticated release
                // can now be offered to remote workers without forcing a
                // pointless restart of the dashboard or its API.
                if(installedWorker)releases.bootVersions.worker=installedWorker;
                return;
            }
            try {recordHubActivation(root,installedWorker);}
            catch(error) {
                console.error('[hub-updates] Activation timestamp: '+error.message);
            }
            // Backend code alone requires a coordinator generation change.
            // Unchanged agents and all separately owned training jobs remain.
            const proc=spawn('systemctl',
                ['--user','restart','bees-experiment-hub-standalone.service'],
                {detached:true,stdio:'ignore',windowsHide:true});
            proc.unref();
        }catch(error) {
            frontend.activationReason='Local activation failed: '+
                String(error.message||error).slice(0,200);
            console.error('[hub-updates] Local activation: '+String(error.message||error));
        }finally {
            hub.softwareMaintenance=false;
            localOperations.activating=false;
            if(!deferredForLocalOperations)localOperations.activationWaiting=false;
            releaseBusy=false;
        }
    }
    releaseCycle();
    const releaseTimer=setInterval(releaseCycle,120000);
    const automationTimer=setInterval(()=>{
        try {
            // A lost worker heartbeat is a durable observation, never a
            // native Stop or a reason to release its reserved capacity.
            hub.noteExpiredAgents();
            // Required evaluators follow each authorized job's frozen
            // schedule. Keep service changes serialized with Hub activation.
            if(!closing&&!localOperations.activating&&!localOperations.activationWaiting&&
                !localOperations.active) {
                localOperations.active++;
                void localServices.ensureJobEvaluationSchedules(hub)
                    .catch(error=>console.warn('[hub-evaluations] Scheduler reconciliation: '+
                        String(error.message||error).slice(0,200)))
                    .finally(()=>{localOperations.active--;});
            }
            const current=hub.automationStatus();
            if(!current.enabled&&!current.restart_rearm_pending)return;
            const status=hub.tickAutomation();
            if(status.last_error)
                console.error('[hub] Native automation disarmed: '+status.last_error);
        }catch(error) {
            hub.disarmUnsafeAutomation(error);
            console.error('[hub] Native automation disarmed: '+String(error.message||error));
        }
    },10000);
    function stop() {
        if(closing)return;
        closing=true;
        clearInterval(automationTimer);
        clearInterval(releaseTimer);
        if(followupTimer)clearTimeout(followupTimer);
        admin.close();
        worker.close();
        if(remoteWorker)remoteWorker.close();
        // Jobs and leases are intentionally retained; the coordinator
        // cannot infer whether native trainers remain alive.
    }
    process.once('SIGINT',stop);
    process.once('SIGTERM',stop);
    console.log('Native-only Experiment Hub: http://'+HOST+':'+PORT);
    console.log('Machine-agent listener: http://'+AGENT_HOST+':'+AGENT_PORT);
    if(tailnet)console.log('Tailnet machine-agent listener: http://'+tailnet+':'+AGENT_PORT);
    console.log('Private registry: '+root);
    console.log('Automation disarmed by default; no Bees or Unity operator loaded.');
}
if(require.main===module)main().catch(error=>{
    console.error('[hub-standalone] '+String(error.message||error));
    process.exitCode=1;
});
module.exports={dataRoot,renderPage,createAdminServer,readJson,main};
