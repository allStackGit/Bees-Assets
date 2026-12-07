'use strict';

// Version-bound ML-Agents adapter. Do not modify Unity's shared package cache.
// The caller prepares an embedded package from the exact locally installed
// 4.2.0 sources, then Unity imports that package normally.
const fs=require('fs');
const path=require('path');
const crypto=require('crypto');
const PACKAGE='com.unity.ml-agents';
const VERSION='4.2.0';
const SOURCES={
    'Runtime/Agent.cs':'b26c141250e0f6cbee24920498c0da61feca200e5e4e5a2dbc6a50bd6bc02c6d',
    'Runtime/Academy.cs':'04a381e44a9e86255f55fcc3e895e8eb6ea2fc8c0af6ea81666661705ad64cc1',
    'Runtime/Communicator/RpcCommunicator.cs':'8d45c74c28167eaf6a647f6e1afcc2004e83a11d9a674cc9025a9b757ea947a2',
};
const sha=bytes=>crypto.createHash('sha256').update(bytes).digest('hex');
function insert(source,anchor,body) {
    if(source.split(anchor).length!==2)throw Error('ML-Agents source anchor changed: '+anchor);
    return source.replace(anchor,body+'\n'+anchor);
}
const AGENT=`
        // Bees: use the existing Agent lifecycle, including reward reset,
        // sensor updates, action masks and vendor action buffers.
        [UnityEngine.Scripting.Preserve]
        public void BeesArenaSendDecision()
        {
            if (!m_Initialized || !(m_Brain is RemotePolicy) || MaxStep != 0)
                throw new InvalidOperationException("Unsupported owned arena Agent configuration.");
            RequestDecision();
            SendInfo();
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaApplyDecision()
        {
            if (!m_RequestAction || !(m_Brain is RemotePolicy))
                throw new InvalidOperationException("No pending arena Agent action.");
            DecideAction();
            AgentStep();
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaIncrementStep()
        {
            AgentIncrementStep();
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaDiscardDecision()
        {
            m_RequestDecision = false;
            m_RequestAction = false;
        }
`;
const ACADEMY=`
#if UNITY_EDITOR || UNITY_STANDALONE
        [UnityEngine.Scripting.Preserve]
        public RpcCommunicator BeesArenaCommunicator()
        {
            if (!(Communicator is RpcCommunicator rpc))
                throw new InvalidOperationException("Owned arenas require the remote RPC communicator.");
            return rpc;
        }

        // Preserve the first Academy reset and the late-agent initialization
        // contract, but never invoke its global per-step Agent callbacks.
        [UnityEngine.Scripting.Preserve]
        public void BeesArenaBeginManualStepping()
        {
            BeesArenaCommunicator().BeesArenaEnable();
            AutomaticSteppingEnabled = false;
            if (!m_HadFirstReset)
                ForcedFullReset();
            if (m_TotalStepCount == 0)
                m_TotalStepCount = 1;
        }
#endif
`;
const RPC=`
        // Exactly one outstanding unary exchange for the existing Python
        // protocol. The next output frame and ordered identity lists belong
        // exclusively to the Unity main thread while this call is in flight.
        private AsyncUnaryCall<UnityMessageProto> m_BeesArenaCall;
        private Dictionary<string, List<int>> m_BeesArenaSentIds;
        private UnityRLInitializationOutputProto m_BeesArenaSentSpecs;
        private ulong m_BeesArenaSentSequence;
        private ulong m_BeesArenaCompletedSequence;
        private ulong m_BeesArenaResetSequence;
        private bool m_BeesArenaEnabled;

        internal void BeesArenaEnable() { m_BeesArenaEnabled = true; }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaExchangePending => m_BeesArenaCall != null;
        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaClosed => !m_IsOpen;
        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaHasOutput => m_NeedCommunicateThisStep;
        [UnityEngine.Scripting.Preserve]
        public ulong BeesArenaResetSequence => m_BeesArenaResetSequence;
        [UnityEngine.Scripting.Preserve]
        public ulong BeesArenaNextSequence => checked(m_BeesArenaSentSequence + 1);
        [UnityEngine.Scripting.Preserve]
        public ulong BeesArenaCompletedSequence => m_BeesArenaCompletedSequence;

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaWaitForProgress()
        {
            if (m_BeesArenaCall == null)
                throw new InvalidOperationException("No outstanding exchange for stalled arenas.");
            // Only called after the scheduler has found no runnable arena.
            // Do not touch Unity objects on the gRPC completion thread.
            m_BeesArenaCall.ResponseAsync.GetAwaiter().GetResult();
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaBeginExchange()
        {
            if (!m_IsOpen)
                throw new InvalidOperationException("Owned arena communicator closed.");
            if (m_BeesArenaCall != null || !m_NeedCommunicateThisStep)
                return false;

            var output = m_CurrentUnityRlOutput;
            var specs = GetTempUnityRlInitializationOutput();
            output.SideChannel = ByteString.CopyFrom(SideChannelManager.GetSideChannelMessage());
            var message = new UnityOutputProto { RlOutput = output };
            if (specs != null)
                message.RlInitializationOutput = specs;

            // Detach, do not clone, the serialized observation frame.
            var next = new UnityRLOutputProto();
            foreach (string name in m_BehaviorNames)
                next.AgentInfos.Add(name, new UnityRLOutputProto.Types.ListAgentInfoProto());
            m_BeesArenaSentIds = m_OrderedAgentsRequestingDecisions;
            m_OrderedAgentsRequestingDecisions = new Dictionary<string, List<int>>();
            m_CurrentUnityRlOutput = next;
            m_BeesArenaSentSpecs = specs;
            m_NeedCommunicateThisStep = false;
            m_BeesArenaSentSequence = BeesArenaNextSequence;
            m_BeesArenaCall = m_Client.ExchangeAsync(WrapMessage(message, 200));
            return true;
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaPollExchange()
        {
            if (m_BeesArenaCall == null || !m_BeesArenaCall.ResponseAsync.IsCompleted)
                return false;
            var call = m_BeesArenaCall;
            m_BeesArenaCall = null;
            UnityMessageProto response;
            try { response = call.ResponseAsync.GetAwaiter().GetResult(); }
            finally { call.Dispose(); }

            if (response.Header.Status != 200 || response.UnityInput?.RlInput == null)
                throw new InvalidOperationException("Owned arena RPC returned no valid input.");
            var input = response.UnityInput.RlInput;
            if (input.Command == CommandProto.Reset)
            {
                // RESET is a process-wide control boundary, not an action
                // acknowledgement. Discard the unsent frame and invalidate
                // all outstanding obligations before the ordinary vendor reset.
                foreach (var list in m_CurrentUnityRlOutput.AgentInfos.Values)
                    list.Value.Clear();
                m_OrderedAgentsRequestingDecisions.Clear();
                m_LastActionsReceived.Clear();
                m_NeedCommunicateThisStep = false;
                SideChannelManager.GetSideChannelMessage();
                m_BeesArenaResetSequence = m_BeesArenaSentSequence;
            }
            else if (input.Command == CommandProto.Quit)
            {
                m_IsOpen = false;
                UpdateEnvironmentWithInput(input);
                return false;
            }

            UpdateSentActionSpec(m_BeesArenaSentSpecs);
            UpdateEnvironmentWithInput(input);
            if (input.Command != CommandProto.Reset)
            {
                foreach (var entry in m_BeesArenaSentIds)
                {
                    if (entry.Value.Count == 0)
                        continue;
                    if (!input.AgentActions.TryGetValue(entry.Key, out var actionList) ||
                        actionList.Value.Count != entry.Value.Count)
                        throw new InvalidOperationException("Owned arena RPC action count mismatch: " + entry.Key);
                    var actions = actionList.ToAgentActionList();
                    for (int i = 0; i < entry.Value.Count; i++)
                    {
                        int id = entry.Value[i];
                        if (!m_LastActionsReceived[entry.Key].ContainsKey(id))
                            throw new InvalidOperationException("Owned arena action identity expired.");
                        m_LastActionsReceived[entry.Key][id] = actions[i];
                    }
                }
            }
            m_BeesArenaSentIds = null;
            m_BeesArenaSentSpecs = null;
            m_BeesArenaCompletedSequence = m_BeesArenaSentSequence;
            return true;
        }
`;
function patchSources(directory) {
    const original={};
    for(const [name,expected] of Object.entries(SOURCES)) {
        const bytes=fs.readFileSync(path.join(directory,name));
        if(sha(bytes)!==expected)throw Error('Unsupported ML-Agents source: '+name);
        original[name]=bytes.toString('utf8');
    }
    return {
        'Runtime/Agent.cs':insert(original['Runtime/Agent.cs'],'        void SendInfo()\n',AGENT),
        'Runtime/Academy.cs':insert(original['Runtime/Academy.cs'],'        public void EnvironmentStep()\n',ACADEMY),
        'Runtime/Communicator/RpcCommunicator.cs':insert(original['Runtime/Communicator/RpcCommunicator.cs'],'        public void DecideBatch()\n',RPC)
            .replace('public void DecideBatch()\n        {','public void DecideBatch()\n        {\n            if (m_BeesArenaEnabled) return;')
            .replace('public void Dispose()\n        {','public void Dispose()\n        {\n            if (m_BeesArenaCall != null)\n            {\n                m_BeesArenaCall.Dispose();\n                m_BeesArenaCall = null;\n                m_IsOpen = false;\n            }'),
    };
}
function prepare(project) {
    const packages=path.join(project,'Packages');
    const destination=path.join(packages,PACKAGE);
    const marker=path.join(destination,'.bees-arena-patch.json');
    const patchIdentity=sha(fs.readFileSync(__filename));
    if(fs.existsSync(destination)) {
        if(!fs.existsSync(marker))throw Error('Refusing to replace an existing unowned embedded ML-Agents package.');
        const record=JSON.parse(fs.readFileSync(marker,'utf8'));
        if(record.patch!==patchIdentity||record.version!==VERSION)
            throw Error('Embedded Bees ML-Agents patch differs; remove the owned embedded package before preparing again.');
        for(const name of Object.keys(SOURCES))
            if(sha(fs.readFileSync(path.join(destination,name)))!==record.files[name])
                throw Error('Embedded ML-Agents source changed: '+name);
        return destination;
    }
    const cache=path.join(project,'Library','PackageCache');
    const candidates=fs.readdirSync(cache).filter(n=>n.startsWith(PACKAGE+'@')).map(n=>path.join(cache,n))
        .filter(n=>JSON.parse(fs.readFileSync(path.join(n,'package.json'),'utf8')).version===VERSION);
    if(candidates.length!==1)throw Error('Expected exactly one installed ML-Agents '+VERSION+' package.');
    const patched=patchSources(candidates[0]);
    const temp=fs.mkdtempSync(path.join(packages,'.bees-mlagents-'));
    try {
        fs.cpSync(candidates[0],temp,{recursive:true});
        const files={};
        for(const [name,source] of Object.entries(patched)) {
            fs.chmodSync(path.join(temp,name),0o644);
            fs.writeFileSync(path.join(temp,name),source);
            files[name]=sha(Buffer.from(source));
        }
        fs.writeFileSync(path.join(temp,'.bees-arena-patch.json'),JSON.stringify({version:VERSION,patch:patchIdentity,files})+'\n');
        fs.renameSync(temp,destination);
    } catch(error) {
        fs.rmSync(temp,{recursive:true,force:true});
        throw error;
    }
    return destination;
}
module.exports={prepare,patchSources};
if(require.main===module) {
    const project=path.resolve(process.argv[2]||path.join(__dirname,'../..'));
    console.log(prepare(project));
}
