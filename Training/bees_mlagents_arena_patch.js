'use strict';

// Version-bound ML-Agents adapter. Do not modify Unity's shared package cache.
// The caller prepares an embedded package from the exact locally installed
// 4.2.0 sources, then Unity imports that package normally.
const fs=require('fs');
const path=require('path');
const crypto=require('crypto');
const PACKAGE='com.unity.ml-agents';
const VERSION='4.2.0';
const VECTOR_PATH='Runtime/Sensors/VectorSensor.cs';
const ASSEMBLY_PATH='Runtime/Unity.ML-Agents.asmdef';
const SOURCES={
    [ASSEMBLY_PATH]:'1b12cebb5674f2a0eebd4cc4989ec9b8348bfb343160d313412d7cc908b844e3',
    [VECTOR_PATH]:'8b1ea625ba0190dbbf3a6ea23137c3ed1950340e62463c869535006354ce70e2',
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

        // Only the synchronous remote-policy submission owns a mapped
        // reservation. Demonstrations and stacked/local sensors keep the
        // original dense contract, including subsequent sensor reads.
        private void BeesCollectMappedObservations()
        {
            var previous = VectorSensor.BeesEligibleSensor;
            VectorSensor.BeesEligibleSensor = m_Brain is RemotePolicy &&
                DemonstrationWriters.Count == 0 && sensors.Count == 1 &&
                object.ReferenceEquals(sensors[0], collectObservationsSensor)
                ? collectObservationsSensor : null;
            try { CollectObservations(collectObservationsSensor); }
            finally { VectorSensor.BeesEligibleSensor = previous; }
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
const VECTOR=`
        // Only the explicitly opted-in Bees 7743-float sensor uses this
        // representation. Logical zero runs advance the cursor without
        // writing data. Keep original float bits, including negative zero.
        internal delegate System.IntPtr BeesReserve(out int capacity, out System.IntPtr positions);
        internal static BeesReserve BeesReserveMapped;
        internal static System.Action<System.IntPtr,System.IntPtr,int> BeesReleaseMapped;
        internal static VectorSensor BeesEligibleSensor;
        private bool m_BeesSparse;
        private int m_BeesCursor, m_BeesBlocks, m_BeesLastBlock, m_BeesCapacity;
        private System.IntPtr m_BeesMapped, m_BeesPositions;

        [UnityEngine.Scripting.Preserve]
        public unsafe void BeesBeginSparseObservation()
        {
            if (BeesReserveMapped == null || BeesEligibleSensor != this ||
                GetType() != typeof(VectorSensor) ||
                m_ObservationSpec.Shape[0] != 7743 || m_Observations.Count != 0 ||
                m_BeesSparse)
                return;
            var address = BeesReserveMapped(out int capacity, out var positions);
            if (address == System.IntPtr.Zero) return;
            m_BeesMapped = address;
            m_BeesPositions = positions;
            m_BeesCapacity = capacity;
            if (positions == System.IntPtr.Zero)
            {
                uint* header = (uint*)address.ToPointer();
                header[0] = 0x324f4242u; // legacy BBO2
                for (int i = 1; i < 9; ++i) header[i] = 0;
            }
            m_BeesSparse = true;
            m_BeesCursor = m_BeesBlocks = 0;
            m_BeesLastBlock = -1;
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesTrySkipZeros(int count)
        {
            if (!m_BeesSparse) return false;
            if (count < 0 || count > 7743 - m_BeesCursor)
            {
                BeesMaterialize();
                return false;
            }
            m_BeesCursor += count;
            return true;
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesTryAddRange(float[] values)
        {
            if (!m_BeesSparse) return false;
            if (values.Length > 7743 - m_BeesCursor)
            {
                BeesMaterialize();
                return false;
            }
            foreach (float value in values)
            {
                if (m_BeesSparse) BeesAddSparse(value);
                else m_Observations.Add(value);
            }
            return true;
        }

        private unsafe void BeesAddSparse(float value)
        {
            int position = m_BeesCursor;
            int bits = System.BitConverter.SingleToInt32Bits(value);
            if (bits == 0) { ++m_BeesCursor; return; }
            int block = position >> 5;
            byte* header = (byte*)m_BeesMapped.ToPointer();
            int* values = (int*)(m_BeesPositions == System.IntPtr.Zero ? header + 36 : header);
            if (block != m_BeesLastBlock)
            {
                // A nearly dense row or a full arena slot takes the
                // existing dense/vendor fallback. Never overrun the map.
                if (m_BeesBlocks == m_BeesCapacity)
                {
                    BeesMaterialize();
                    m_Observations.Add(value);
                    return;
                }
                m_BeesLastBlock = block;
                if (m_BeesPositions == System.IntPtr.Zero)
                    header[4 + (block >> 3)] |= (byte)(1 << (block & 7));
                else
                    ((ushort*)m_BeesPositions.ToPointer())[m_BeesBlocks] = (ushort)block;
                int start = m_BeesBlocks++ * 32;
                for (int i = 0; i < 32; ++i) values[start+i] = 0;
            }
            values[(m_BeesBlocks - 1) * 32 + (position & 31)] = bits;
            ++m_BeesCursor;
        }

        internal bool BeesTryGetMappedBlocks(out System.IntPtr address, out System.IntPtr positions,
            out int count, out int capacity)
        {
            address = m_BeesMapped;
            positions = m_BeesPositions;
            count = m_BeesBlocks;
            capacity = m_BeesCapacity;
            return m_BeesSparse && m_BeesCursor == 7743;
        }

        internal void BeesCommitMapped()
        {
            // The remote request has consumed this sensor. No subsequent
            // reader may borrow a published arena's overwriteable memory.
            m_BeesSparse = false;
            m_BeesMapped = m_BeesPositions = System.IntPtr.Zero;
        }

        private unsafe void BeesMaterialize()
        {
            if (!m_BeesSparse) return;
            if (BeesReleaseMapped == null)
                throw new System.InvalidOperationException("Mapped observation owner has closed.");
            byte* header = (byte*)m_BeesMapped.ToPointer();
            float* values = (float*)(m_BeesPositions == System.IntPtr.Zero ? header + 36 : header);
            m_Observations.Clear();
            for (int i = 0; i < m_BeesCursor; i++) m_Observations.Add(0f);
            int source = 0;
            for (int block = 0; block < (m_BeesCursor + 31) / 32; block++)
            {
                if (m_BeesPositions == System.IntPtr.Zero)
                {
                    if ((header[4 + (block >> 3)] & (1 << (block & 7))) == 0) continue;
                }
                else if (source / 32 >= m_BeesBlocks ||
                    ((ushort*)m_BeesPositions.ToPointer())[source / 32] != block) continue;
                int stop = System.Math.Min(m_BeesCursor, block * 32 + 32);
                for (int i = block * 32; i < stop; i++)
                    m_Observations[i] = values[source++];
                source += 32 - (stop - block * 32);
            }
            BeesReleaseMapped(m_BeesMapped,m_BeesPositions,m_BeesCapacity);
            BeesCommitMapped();
        }
`;
const VECTOR_EDITS=[
    ['public int Write(ObservationWriter writer)\n        {',
     'public int Write(ObservationWriter writer)\n        {\n            BeesMaterialize();'],
    ['internal ReadOnlyCollection<float> GetObservations()\n        {',
     'internal ReadOnlyCollection<float> GetObservations()\n        {\n            BeesMaterialize();'],
    ['void Clear()\n        {','void Clear()\n        {\n            m_BeesSparse = false;'],
    ['            m_Observations.Add(obs);',
     '            if (m_BeesSparse)\n            {\n                if (m_BeesCursor < 7743) { BeesAddSparse(obs); return; }\n                BeesMaterialize();\n            }\n            m_Observations.Add(obs);'],
];
function patchVector(source) {
    for(const [before,after] of VECTOR_EDITS) {
        if(source.split(before).length!==2)throw Error('VectorSensor anchor changed: '+before);
        source=source.replace(before,after);
    }
    return insert(source,'        void Clear()\n',VECTOR);
}
const RPC=`
        // Each RPC owns its detached observation frame and ordered action
        // identities until completion. Legacy Python retains one outstanding
        // frame; the tagged protocol can own one per arena on the same channel.
        private sealed class BeesArenaFrame
        {
            internal readonly Dictionary<string, List<int>> Ids;
            internal readonly UnityRLInitializationOutputProto Specs;
            internal readonly AsyncUnaryCall<UnityMessageProto> Call;
            internal readonly ulong Epoch, Boundary;
            internal readonly int Arena;
            internal UnityMessageProto MappedReply;

            internal BeesArenaFrame(Dictionary<string, List<int>> ids,
                UnityRLInitializationOutputProto specs, AsyncUnaryCall<UnityMessageProto> call,
                ulong epoch, ulong boundary, int arena)
            {
                Ids = ids;
                Specs = specs;
                Call = call;
                Epoch = epoch;
                Boundary = boundary;
                Arena = arena;
            }
        }

        // Main-thread capture scopes retain everything generated by the
        // arena's scripts, including terminal observations emitted directly
        // by Agent.EndEpisode and the corresponding stats side channels.
        private sealed class BeesArenaOutput
        {
            internal UnityRLOutputProto Output = new UnityRLOutputProto();
            internal Dictionary<string, List<int>> Ids = new Dictionary<string, List<int>>();
            internal bool Pending;
            internal bool PublishedObservations;
            internal System.IO.MemoryStream SideChannels;
            internal int SharedObservationCursor;
            internal uint IndexedObservationToken;
            internal bool IndexedObservationReserved;
            internal System.IO.MemoryMappedFiles.MemoryMappedViewAccessor IndexedObservationView;
            internal int MappedRowCount;
            internal int MappedVendorRows;
        }

        private readonly Dictionary<int, BeesArenaOutput> m_BeesArenaOutputs =
            new Dictionary<int, BeesArenaOutput>();
        private BeesArenaOutput m_BeesGlobalOutput;
        private int m_BeesCaptureArena = -1;

        private BeesArenaFrame m_BeesArenaFrame;
        private readonly Dictionary<int, BeesArenaFrame> m_BeesTaggedFrames =
            new Dictionary<int, BeesArenaFrame>();
        private ulong m_BeesArenaSentSequence;
        private ulong m_BeesArenaCompletedSequence;
        private ulong m_BeesArenaResetSequence;
        private ulong m_BeesControlSerial;
        private readonly HashSet<int> m_BeesResetArenas = new HashSet<int>();
        private UnityMessageProto m_BeesResetReply;
        private int m_BeesTaggedArenaCount;
        private bool m_BeesCompactObservations;
        private System.IO.MemoryMappedFiles.MemoryMappedFile m_BeesActionMemory;
        private System.IO.MemoryMappedFiles.MemoryMappedViewAccessor m_BeesActionView;
        private float[][] m_BeesSharedContinuous;
        private int[][] m_BeesSharedDiscrete;
        private const int BeesActionCapacity = 4096;
        private const int BeesActionWidth = 11;
        private const int BeesActionPackedWidth = 5 * BeesActionWidth + 1;
        private const int BeesActionRowBytes = BeesActionPackedWidth * 4;
        private const int BeesActionHeader = 64;
        private const int BeesActionSlotHeader = 32;
        private const int BeesReadyOffset = BeesActionSlotHeader + BeesActionCapacity * BeesActionRowBytes;
        private const int BeesActionSlotBytes = BeesReadyOffset + BeesActionCapacity * 8;
        private const long BeesObservationBase = BeesActionHeader + 16L * BeesActionSlotBytes;
        private const int BeesObservationSlotBytes = 4 * 1024 * 1024;
        private const long BeesControlBase = BeesObservationBase + 16L * BeesObservationSlotBytes;
        private const int BeesControlHeader = 64;
        private const int BeesRequestBytes = 8 * 1024 * 1024;
        private const int BeesReplyBytes = 256 * 1024;
        private const int BeesControlSlotBytes = BeesControlHeader + BeesRequestBytes + BeesReplyBytes;
        private const long BeesGlobalControlBase = BeesControlBase + 16L * BeesControlSlotBytes;
        private const long BeesSharedFileBytes = BeesGlobalControlBase + BeesControlHeader + BeesReplyBytes;
        private ulong m_BeesGlobalControlVersion;
        private bool m_BeesMappedControl;
        private int m_BeesNotifyFd = -1;
        private System.IO.MemoryMappedFiles.MemoryMappedViewStream[] m_BeesMappedRequests;
        private System.IO.BinaryWriter[] m_BeesMappedWriters;
        private readonly Dictionary<string, byte[]> m_BeesBehaviorBytes = new Dictionary<string, byte[]>();
        private byte[] m_BeesMappedReplyBytes;
        private const int BeesMappedHeader = 16;
        private const int BeesMappedRowBytes = 40;

        [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "open", SetLastError = true)]
        private static extern int BeesOpenNotify(string filename, int flags);
        [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "write", SetLastError = true)]
        private static extern IntPtr BeesWriteNotify(int fd, ref byte value, UIntPtr count);
        [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "close")]
        private static extern int BeesCloseNotify(int fd);

        private long BeesControlOffset(int arena) => BeesControlBase + (long)arena * BeesControlSlotBytes;

        private void BeesOpenMappedControl(int arenaCount)
        {
            string filename = Environment.GetEnvironmentVariable("BEES_ARENA_ACTION_MEMORY");
            m_BeesNotifyFd = BeesOpenNotify(filename + ".notify", 1 | 2048 | 524288);
            if (m_BeesNotifyFd < 0)
                throw new InvalidOperationException("Cannot open mapped arena readiness pipe.");
            m_BeesMappedRequests = new System.IO.MemoryMappedFiles.MemoryMappedViewStream[arenaCount];
            m_BeesMappedWriters = new System.IO.BinaryWriter[arenaCount];
            for (int arena = 0; arena < arenaCount; arena++)
            {
                m_BeesMappedRequests[arena] = m_BeesActionMemory.CreateViewStream(
                    BeesControlOffset(arena) + BeesControlHeader, BeesRequestBytes,
                    System.IO.MemoryMappedFiles.MemoryMappedFileAccess.Write);
                m_BeesMappedWriters[arena] = new System.IO.BinaryWriter(m_BeesMappedRequests[arena]);
            }
            m_BeesMappedReplyBytes = new byte[BeesReplyBytes];
            m_BeesMappedControl = true;
            m_BeesActionView.Write(20,1);
        }

        private IntPtr BeesObservationAddress(int arena, int offset)
        {
            return new IntPtr(m_BeesActionView.SafeMemoryMappedViewHandle
                .DangerousGetHandle().ToInt64() + m_BeesActionView.PointerOffset +
                BeesObservationBase + (long)arena * BeesObservationSlotBytes + offset);
        }

        private const int BeesChunkRows = 512;
        private const int BeesChunkBlocks = 8192;
        private const int BeesChunkOffsets = 64;
        private const int BeesChunkPositions = BeesChunkOffsets + (BeesChunkRows + 1) * 8;
        private const int BeesChunkValues = (BeesChunkPositions + BeesChunkBlocks * 2 + 63) & ~63;
        private const int BeesChunkBytes = BeesChunkValues + (BeesChunkBlocks + 1) * 128;

        private unsafe byte* BeesIndexedBase(BeesArenaOutput output)
        {
            return (byte*)(output.IndexedObservationView.SafeMemoryMappedViewHandle
                .DangerousGetHandle().ToInt64() + output.IndexedObservationView.PointerOffset);
        }

        private void BeesRefreshObservationChunk(BeesArenaOutput output)
        {
            long descriptor = BeesControlOffset(m_BeesCaptureArena) + 48;
            uint token = m_BeesActionView.ReadUInt32(descriptor + 12);
            if (token == output.IndexedObservationToken) return;
            if (output.IndexedObservationReserved)
                throw new InvalidOperationException("Observation chunk changed during a reservation.");
            output.IndexedObservationView?.Dispose();
            output.IndexedObservationView = null;
            output.IndexedObservationToken = token;
            if (token == 0) return;
            uint pid = m_BeesActionView.ReadUInt32(descriptor);
            uint fd = m_BeesActionView.ReadUInt32(descriptor + 4);
            uint offset = m_BeesActionView.ReadUInt32(descriptor + 8);
            try
            {
                using (var file = System.IO.MemoryMappedFiles.MemoryMappedFile.CreateFromFile(
                    "/proc/" + pid + "/fd/" + fd, System.IO.FileMode.Open, null, 0,
                    System.IO.MemoryMappedFiles.MemoryMappedFileAccess.ReadWrite))
                    output.IndexedObservationView = file.CreateViewAccessor(offset, BeesChunkBytes,
                        System.IO.MemoryMappedFiles.MemoryMappedFileAccess.ReadWrite);
            }
            catch (Exception ex) when (ex is System.IO.IOException || ex is UnauthorizedAccessException)
            {
                UnityEngine.Debug.LogWarning("Bees direct observation mapping unavailable: " + ex.Message);
            }
        }

        private unsafe IntPtr BeesReserveObservation(out int capacity, out IntPtr positions)
        {
            capacity = 0;
            positions = IntPtr.Zero;
            if (m_BeesActionView == null || (!m_BeesMappedControl && !m_BeesCompactObservations) ||
                m_BeesCaptureArena < 0 || m_BeesTaggedFrames.ContainsKey(m_BeesCaptureArena))
                return IntPtr.Zero;
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            // Indexed chunks belong to the Linux mapped-control producer.
            // Tagged RPC (including Windows) uses the same sparse bitmap
            // capture directly in its existing shared observation slot.
            if (m_BeesMappedControl)
                BeesRefreshObservationChunk(output);
            if (output.IndexedObservationView != null)
            {
                if (output.IndexedObservationReserved) return IntPtr.Zero;
                byte* source = BeesIndexedBase(output);
                uint* header = (uint*)source;
                if (header[0] != 0x31434f42u || header[1] != output.IndexedObservationToken ||
                    header[2] > BeesChunkRows || header[3] > BeesChunkBlocks)
                    throw new InvalidOperationException("Invalid direct observation chunk.");
                if (header[2] == BeesChunkRows || header[3] == BeesChunkBlocks)
                    return IntPtr.Zero;
                capacity = Math.Min((BeesObservationWidth + 31) / 32, BeesChunkBlocks - (int)header[3]);
                positions = new IntPtr(source + BeesChunkPositions + (int)header[3] * 2);
                output.IndexedObservationReserved = true;
                return new IntPtr(source + BeesChunkValues + (int)header[3] * 128);
            }
            int first = (output.SharedObservationCursor + 3) & ~3;
            int available = BeesObservationSlotBytes - first;
            if (available < 36) return IntPtr.Zero;
            // Reserve at most the largest strictly smaller-than-dense
            // BBO2 record. Nested captures cannot overwrite its extent.
            capacity = Math.Min((BeesObservationWidth * 4 - 37) / 128,
                                (available - 36) / 128);
            output.SharedObservationCursor = first + 36 + capacity * 128;
            return BeesObservationAddress(m_BeesCaptureArena, first);
        }

        private unsafe int BeesFinishIndexedObservation(IntPtr address, IntPtr positions,
            int capacity, int count, bool commit)
        {
            if (m_BeesCaptureArena < 0 || m_BeesTaggedFrames.ContainsKey(m_BeesCaptureArena))
                throw new InvalidOperationException("Indexed observation has no capture owner.");
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            if (!output.IndexedObservationReserved || output.IndexedObservationView == null)
                throw new InvalidOperationException("Indexed observation reservation expired.");
            byte* source = BeesIndexedBase(output);
            uint* header = (uint*)source;
            int row = checked((int)header[2]), used = checked((int)header[3]);
            if (row >= BeesChunkRows || used > BeesChunkBlocks || count < 0 ||
                count > capacity || count > BeesChunkBlocks - used ||
                address != new IntPtr(source + BeesChunkValues + used * 128) ||
                positions != new IntPtr(source + BeesChunkPositions + used * 2))
                throw new InvalidOperationException("Invalid indexed observation reservation.");
            if (commit)
            {
                ((long*)(source + BeesChunkOffsets))[row + 1] = used + count;
                header[3] = (uint)(used + count);
                header[2] = (uint)(row + 1);
            }
            output.IndexedObservationReserved = false;
            return row;
        }

        private int BeesFinishObservation(IntPtr address, int capacity, int used)
        {
            if (m_BeesCaptureArena < 0 ||
                m_BeesTaggedFrames.ContainsKey(m_BeesCaptureArena) ||
                capacity < 0 || used < 0 || used > 36 + capacity * 128)
                throw new InvalidOperationException("Invalid mapped observation reservation.");
            long offset = address.ToInt64() -
                BeesObservationAddress(m_BeesCaptureArena, 0).ToInt64();
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            long end = offset + 36 + capacity * 128;
            if (offset < 0 || (offset & 3) != 0 ||
                end > output.SharedObservationCursor || end > BeesObservationSlotBytes)
                throw new InvalidOperationException("Mapped observation escaped its arena.");
            // Ordinary synchronous submission reclaims the unused tail.
            // If a nested capture followed this reservation, leave its
            // committed bytes untouched; any gap dies with the frame.
            if (end == output.SharedObservationCursor)
                output.SharedObservationCursor = checked((int)offset + used);
            return checked((int)offset);
        }

        private void BeesWriteMappedRow(string behavior, int id, int group, float reward,
            float groupReward, uint flags, uint reference, uint maskCount, ulong mask)
        {
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            int behaviorIndex = m_BehaviorNames.IndexOf(behavior);
            if (behaviorIndex < 0 || BeesMappedHeader + (long)(output.MappedRowCount + 1) *
                BeesMappedRowBytes > BeesRequestBytes)
                throw new InvalidOperationException("Mapped agent metadata capacity exceeded.");
            var stream = m_BeesMappedRequests[m_BeesCaptureArena];
            var writer = m_BeesMappedWriters[m_BeesCaptureArena];
            stream.Position = BeesMappedHeader + (long)output.MappedRowCount++ * BeesMappedRowBytes;
            writer.Write(behaviorIndex);
            writer.Write(id);
            writer.Write(group);
            writer.Write(reward);
            writer.Write(groupReward);
            writer.Write(flags);
            writer.Write(reference);
            writer.Write(maskCount);
            writer.Write(mask);
        }

        // Capture ordinary agent metadata at its source, directly in the
        // mapped request slot. Do not build AgentInfoProto/ObservationProto
        // objects merely to serialize their fields again at publication.
        private bool BeesCaptureMappedAgent(string behavior, AgentInfo info, List<ISensor> sensors)
        {
            if (!m_BeesMappedControl || m_BeesCaptureArena < 0 ||
                m_BeesTaggedFrames.ContainsKey(m_BeesCaptureArena) ||
                !m_SentBrainKeys.Contains(behavior) || sensors.Count != 1 ||
                !(sensors[0] is VectorSensor vector) || vector.GetType() != typeof(VectorSensor))
                return false;
            var spec = vector.GetObservationSpec();
            int maskCount = info.discreteActionMasks == null ? 0 : info.discreteActionMasks.Length;
            if (spec.Shape.Length != 1 || spec.Shape[0] != BeesObservationWidth || maskCount > 64)
                return false;
            uint reference;
            uint encoding = 0;
            if (vector.BeesTryGetMappedBlocks(out var address, out var positions,
                out int count, out int capacity))
            {
                if (positions != IntPtr.Zero)
                {
                    reference = (uint)BeesFinishIndexedObservation(address, positions, capacity, count, true);
                    encoding = 16u;
                }
                else
                {
                    int first = BeesFinishObservation(address, capacity, 36 + count * 128);
                    reference = (uint)first | ((uint)count << 22);
                    encoding = 8u;
                }
                vector.BeesCommitMapped();
            }
            else
            {
                var values = vector.GetObservations();
                if (values.Count != BeesObservationWidth) return false;
                int first = BeesWriteObservation(null, BeesObservationWidth * 4, values);
                if (first < 0) return false;
                reference = (uint)first;
            }
            ulong mask = 0;
            for (int i = 0; i < maskCount; i++)
                if (info.discreteActionMasks[i]) mask |= 1UL << i;
            uint flags = encoding | (info.done ? 1u : 0u) | (info.maxStepReached ? 2u : 0u);
            BeesWriteMappedRow(behavior, info.episodeId, info.groupId, info.reward,
                info.groupReward, flags, reference, (uint)maskCount, mask);
            return true;
        }

        private void BeesCaptureVendorAgent(string behavior)
        {
            if (!m_BeesMappedControl || m_BeesCaptureArena < 0) return;
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            int index = m_CurrentUnityRlOutput.AgentInfos[behavior].Value.Count - 1;
            BeesWriteMappedRow(behavior, 0, 0, 0f, 0f, 4u, (uint)index, 0u, 0UL);
            output.MappedVendorRows++;
        }

        private void BeesPublishMappedRequest(int arena, ulong epoch, ulong boundary, UnityMessageProto request)
        {
            var output = m_BeesArenaOutputs[arena];
            var stream = m_BeesMappedRequests[arena];
            var writer = m_BeesMappedWriters[arena];
            var side = request.UnityOutput.RlOutput.SideChannel;
            request.UnityOutput.RlOutput.SideChannel = ByteString.Empty;
            int vendorSize = output.MappedVendorRows != 0 ||
                request.UnityOutput.RlInitializationOutput != null ? request.CalculateSize() : 0;
            stream.Position = BeesMappedHeader + (long)output.MappedRowCount * BeesMappedRowBytes;
            foreach (string name in m_BehaviorNames)
            {
                if (!m_BeesBehaviorBytes.TryGetValue(name, out var bytes))
                {
                    bytes = System.Text.Encoding.UTF8.GetBytes(name);
                    m_BeesBehaviorBytes.Add(name,bytes);
                }
                writer.Write(bytes.Length);
                writer.Write(bytes);
            }
            side.WriteTo(stream);
            if (vendorSize != 0) request.WriteTo(stream);
            int size = checked((int)stream.Position);
            stream.Position = 0;
            writer.Write(output.MappedRowCount);
            writer.Write(m_BehaviorNames.Count);
            writer.Write(side.Length);
            writer.Write(vendorSize);
            output.MappedRowCount = 0;
            output.MappedVendorRows = 0;
            // An abandoned sensor reservation never committed a row.
            output.IndexedObservationReserved = false;
            long offset = BeesControlOffset(arena);
            m_BeesActionView.Write(offset + 32, 0UL);
            m_BeesActionView.Write(offset, epoch);
            m_BeesActionView.Write(offset + 8, boundary);
            m_BeesActionView.Write(offset + 16, size);
            System.Threading.Thread.MemoryBarrier();
            byte value = (byte)arena;
            if (BeesWriteNotify(m_BeesNotifyFd, ref value, new UIntPtr(1u)).ToInt64() != 1)
                throw new InvalidOperationException("Cannot publish mapped arena readiness.");
        }

        private void BeesApplyMappedControls()
        {
            while (true)
            {
                ulong version = m_BeesActionView.ReadUInt64(BeesGlobalControlBase);
                if (version == m_BeesGlobalControlVersion) return;
                if ((version & 1UL) != 0)
                {
                    System.Threading.Thread.Yield();
                    continue;
                }
                System.Threading.Thread.MemoryBarrier();
                int size = m_BeesActionView.ReadInt32(BeesGlobalControlBase + 8);
                if (size <= 0 || size > BeesReplyBytes)
                    throw new InvalidOperationException("Invalid mapped process control size.");
                if (m_BeesActionView.ReadArray(BeesGlobalControlBase + BeesControlHeader,
                    m_BeesMappedReplyBytes,0,size) != size)
                    throw new InvalidOperationException("Incomplete mapped process controls.");
                System.Threading.Thread.MemoryBarrier();
                if (m_BeesActionView.ReadUInt64(BeesGlobalControlBase) != version)
                    continue;
                var response = UnityMessageProto.Parser.ParseFrom(m_BeesMappedReplyBytes,0,size);
                BeesArenaApplyControls(response);
                m_BeesGlobalControlVersion = version;
                System.Threading.Thread.MemoryBarrier();
                m_BeesActionView.Write(BeesGlobalControlBase + 16,m_BeesControlSerial);
                return;
            }
        }

        private bool BeesTryReadMappedReply(BeesArenaFrame frame)
        {
            if (frame.MappedReply != null) return true;
            long offset = BeesControlOffset(frame.Arena);
            if (m_BeesActionView.ReadUInt64(offset + 32) != frame.Boundary)
                return false;
            System.Threading.Thread.MemoryBarrier();
            if (m_BeesActionView.ReadUInt64(offset + 24) != frame.Epoch)
                throw new InvalidOperationException("Mapped arena reply epoch mismatch.");
            int size = m_BeesActionView.ReadInt32(offset + 40);
            var command = (CommandProto)m_BeesActionView.ReadInt32(offset + 44);
            if (size < 0 || size > BeesReplyBytes ||
                (command != CommandProto.Step && command != CommandProto.Reset))
                throw new InvalidOperationException("Invalid mapped arena reply.");
            if (size == 0)
            {
                frame.MappedReply = new UnityMessageProto
                {
                    Header = new HeaderProto { Status = 200 },
                    UnityInput = new UnityInputProto { RlInput = new UnityRLInputProto { Command = command } }
                };
            }
            else
            {
                if (m_BeesActionView.ReadArray(offset + BeesControlHeader + BeesRequestBytes,
                    m_BeesMappedReplyBytes, 0, size) != size)
                    throw new InvalidOperationException("Incomplete mapped arena controls.");
                frame.MappedReply = UnityMessageProto.Parser.ParseFrom(m_BeesMappedReplyBytes, 0, size);
                if (frame.MappedReply.UnityInput?.RlInput?.Command != command)
                    throw new InvalidOperationException("Mapped control command mismatch.");
            }
            return true;
        }

        private void BeesCloseMappedControl()
        {
            if (m_BeesActionView != null)
            {
                foreach (var output in m_BeesArenaOutputs.Values)
                    output.IndexedObservationView?.Dispose();
                VectorSensor.BeesReserveMapped = null;
                VectorSensor.BeesReleaseMapped = null;
                VectorSensor.BeesEligibleSensor = null;
            }
            if (m_BeesNotifyFd >= 0)
            {
                BeesCloseNotify(m_BeesNotifyFd);
                m_BeesNotifyFd = -1;
            }
            if (m_BeesMappedWriters != null)
                foreach (var writer in m_BeesMappedWriters) writer?.Dispose();
            if (m_BeesMappedRequests != null)
                foreach (var stream in m_BeesMappedRequests) stream?.Dispose();
        }

        private void BeesOpenActionMemory(int arenaCount)
        {
            string filename = Environment.GetEnvironmentVariable("BEES_ARENA_ACTION_MEMORY");
            if (String.IsNullOrEmpty(filename))
                throw new InvalidOperationException("Missing shared arena action memory.");
            if (Environment.OSVersion.Platform == PlatformID.Win32NT)
            {
                // Python holds a writable mapping throughout this player
                // generation. The default path overload denies sharing writes.
                var file = new System.IO.FileStream(filename, System.IO.FileMode.Open,
                    System.IO.FileAccess.ReadWrite, System.IO.FileShare.ReadWrite);
                try
                {
                    m_BeesActionMemory = System.IO.MemoryMappedFiles.MemoryMappedFile.CreateFromFile(
                        file, null, 0, System.IO.MemoryMappedFiles.MemoryMappedFileAccess.ReadWrite,
                        System.IO.HandleInheritability.None, false);
                }
                catch { file.Dispose(); throw; }
            }
            else
                m_BeesActionMemory = System.IO.MemoryMappedFiles.MemoryMappedFile.CreateFromFile(
                    filename, System.IO.FileMode.Open, null, 0, System.IO.MemoryMappedFiles.MemoryMappedFileAccess.ReadWrite);
            m_BeesActionView = m_BeesActionMemory.CreateViewAccessor(0, BeesSharedFileBytes);
            if (m_BeesActionView.Capacity != BeesSharedFileBytes ||
                m_BeesActionView.ReadUInt32(0) != 0x384D4142u ||
                m_BeesActionView.ReadInt32(4) != arenaCount ||
                m_BeesActionView.ReadInt32(8) != BeesActionCapacity ||
                m_BeesActionView.ReadInt32(12) != BeesActionWidth)
                throw new InvalidOperationException("Incompatible shared arena action layout.");
            m_BeesSharedContinuous = new float[arenaCount][];
            m_BeesSharedDiscrete = new int[arenaCount][];
            for (int arena = 0; arena < arenaCount; arena++)
            {
                m_BeesSharedContinuous[arena] = new float[BeesActionCapacity * BeesActionWidth];
                m_BeesSharedDiscrete[arena] = new int[BeesActionCapacity * BeesActionWidth];
            }
            VectorSensor.BeesReserveMapped = BeesReserveObservation;
            VectorSensor.BeesReleaseMapped = (address, positions, capacity) =>
            {
                if (positions == IntPtr.Zero) BeesFinishObservation(address, capacity, 0);
                else BeesFinishIndexedObservation(address, positions, capacity, 0, false);
            };
            m_BeesActionView.Write(16, 1);
        }

        [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
        private struct BeesFutexTimeout
        {
            internal long Seconds;
            internal long Nanoseconds;
        }

        [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "syscall", SetLastError = true)]
        private static extern long BeesFutex(long number, IntPtr address, int operation,
            uint expected, ref BeesFutexTimeout timeout, IntPtr address2, int value3);

        private void BeesWaitSharedProgress(uint observed, bool rpcPending)
        {
            // Early asynchronous publication is only negotiated on Linux.
            // A normal RPC reply follows the collector's commit; it must
            // never wait for a POSIX futex on a Windows player.
            if (Environment.OSVersion.Platform == PlatformID.Win32NT)
                throw new InvalidOperationException("Shared actions were not committed before the RPC reply.");
            var timeout = new BeesFutexTimeout { Seconds = 0,
                Nanoseconds = rpcPending ? 250000 : 20000000 };
            var address = new IntPtr(m_BeesActionView.SafeMemoryMappedViewHandle
                .DangerousGetHandle().ToInt64() + m_BeesActionView.PointerOffset + 24);
            BeesFutex(202, address, 0, observed, ref timeout, IntPtr.Zero, 0);
        }

        private bool BeesSharedActionsReady(int arena, BeesArenaFrame frame)
        {
            if (m_BeesActionView == null) return true;
            long offset = BeesActionHeader + (long)arena * BeesActionSlotBytes;
            // The STEP control reply orders the arm header before this read.
            // A normal commit or RESET has no early readiness obligation.
            if (m_BeesActionView.ReadUInt64(offset + 8) != frame.Boundary)
                return !m_BeesMappedControl;
            System.Threading.Thread.MemoryBarrier();
            if (m_BeesActionView.ReadUInt64(offset) != frame.Epoch)
                return !m_BeesMappedControl;
            if (m_BeesActionView.ReadInt32(offset + 20) != 1)
                return true;
            int first = 0;
            foreach (var entry in frame.Ids.OrderBy(pair => pair.Key, StringComparer.Ordinal))
            {
                if (entry.Value.Count == 0) continue;
                if (m_BeesActionView.ReadUInt64(offset + BeesReadyOffset + first * 8L) != frame.Boundary)
                    return false;
                first += entry.Value.Count;
            }
            // Aligned release stores from the inference owner and this
            // acquire fence order the packed record before simulation reads.
            System.Threading.Thread.MemoryBarrier();
            return true;
        }

        private unsafe void BeesApplySharedActions(int arena, BeesArenaFrame frame)
        {
            long offset = BeesActionHeader + (long)arena * BeesActionSlotBytes;
            int count = frame.Ids.Values.Sum(ids => ids.Count);
            if (count > BeesActionCapacity || m_BeesActionView.ReadUInt64(offset) != frame.Epoch ||
                m_BeesActionView.ReadUInt64(offset + 8) != frame.Boundary ||
                m_BeesActionView.ReadInt32(offset + 16) != count)
                throw new InvalidOperationException("Shared arena action boundary mismatch.");
            var continuous = m_BeesSharedContinuous[arena];
            var discrete = m_BeesSharedDiscrete[arena];
            // The matching release markers establish ownership of the
            // packed record until this arena advances. Copy only the
            // clipped continuous and discrete fields consumed by Agent.
            // Training actions, log probabilities and entropy never need
            // a managed Unity array.
            float* packed = (float*)(m_BeesActionView.SafeMemoryMappedViewHandle
                .DangerousGetHandle().ToInt64() + m_BeesActionView.PointerOffset +
                offset + BeesActionSlotHeader);
            for (int i = 0; i < count; i++)
                for (int j = 0; j < BeesActionWidth; j++)
                {
                    int destination = i * BeesActionWidth + j;
                    int source = i * BeesActionPackedWidth + j;
                    continuous[destination] = packed[source + BeesActionWidth];
                    discrete[destination] = (int)packed[source + 2 * BeesActionWidth];
                }
            int row = 0;
            foreach (var entry in frame.Ids.OrderBy(pair => pair.Key, StringComparer.Ordinal))
            {
                if (entry.Value.Count == 0) continue;
                if (!m_LastActionsReceived.TryGetValue(entry.Key, out var stored))
                    throw new InvalidOperationException("Shared arena action identity expired.");
                foreach (int id in entry.Value)
                {
                    if (!stored.ContainsKey(id))
                        throw new InvalidOperationException("Shared arena action identity expired.");
                    int first = row++ * BeesActionWidth;
                    stored[id] = new ActionBuffers(new ActionSegment<float>(continuous, first, BeesActionWidth),
                        new ActionSegment<int>(discrete, first, BeesActionWidth));
                }
            }
        }
        private const int BeesObservationWidth = 7743;
        private const int BeesObservationBlocks = (BeesObservationWidth + 31) / 32;
        private const int BeesObservationHeader = 4 + (BeesObservationBlocks + 7) / 8;
        private byte[] m_BeesObservationBytes;
        private int[] m_BeesObservationBits;
        private float[] m_BeesDenseObservation;
        private readonly byte[] m_BeesObservationReference = new byte[12];

        // A descriptor replaces the numeric protobuf payload. The mapped
        // bytes are written once and stay owned by this arena until STEP.
        private int BeesWriteObservation(byte[] compact, int size, IList<float> dense = null)
        {
            if (m_BeesActionView == null || m_BeesTaggedFrames.ContainsKey(m_BeesCaptureArena))
                return -1;
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            int first = (output.SharedObservationCursor + 3) & ~3;
            if (size > BeesObservationSlotBytes - first)
                return -1;
            long address = BeesObservationBase + (long)m_BeesCaptureArena * BeesObservationSlotBytes + first;
            if (dense == null)
                m_BeesActionView.WriteArray(address, compact, 0, size);
            else
            {
                if (m_BeesDenseObservation == null) m_BeesDenseObservation = new float[BeesObservationWidth];
                dense.CopyTo(m_BeesDenseObservation, 0);
                m_BeesActionView.WriteArray(address, m_BeesDenseObservation, 0, BeesObservationWidth);
            }
            output.SharedObservationCursor = first + size;
            return first;
        }

        private ByteString BeesStoreObservation(byte[] compact, int size, IList<float> dense = null)
        {
            int first = BeesWriteObservation(compact,size,dense);
            return first < 0 ? null : BeesObservationReference(first,size);
        }

        private ByteString BeesObservationReference(int first, int size)
        {
            var reference = m_BeesObservationReference;
            reference[0] = 66; reference[1] = 83; reference[2] = 79; reference[3] = 49; // BSO1
            for (int i = 0; i < 4; i++)
            {
                reference[4 + i] = (byte)(first >> (8 * i));
                reference[8 + i] = (byte)(size >> (8 * i));
            }
            return ByteString.CopyFrom(reference);
        }

        private static ObservationProto BeesObservationDescriptor(ISensor sensor, ByteString bytes)
        {
            var spec = sensor.GetObservationSpec();
            var result = new ObservationProto
            {
                CompressedData = bytes,
                CompressionType = CompressionTypeProto.None,
                Name = sensor.GetName(),
                ObservationType = (ObservationTypeProto)spec.ObservationType
            };
            result.Shape.Add(BeesObservationWidth);
            for (int i = 0; i < spec.DimensionProperties.Length; i++)
                result.DimensionProperties.Add((int)spec.DimensionProperties[i]);
            return result;
        }

        // Same 32-float block convention used by the learner's retained
        // observation table. The private tagged protocol keeps the vendor
        // observation spec intact and negotiates this encoding explicitly.
        // No protobuf float array is constructed for a sparse vector.
        private ObservationProto BeesArenaObservation(ISensor sensor)
        {
            if (!m_BeesCompactObservations || m_BeesCaptureArena < 0 ||
                !(sensor is VectorSensor vector) || sensor.GetType() != typeof(VectorSensor))
                return sensor.GetObservationProto(m_ObservationWriter);
            var spec = sensor.GetObservationSpec();
            if (spec.Shape.Length != 1 || spec.Shape[0] != BeesObservationWidth)
                return sensor.GetObservationProto(m_ObservationWriter);
            // The tagged RPC path publishes the existing shared bitmap
            // descriptor, without building a dense list or copying values.
            // Keep indexed producer rows on their negotiated mapped path.
            if (vector.BeesTryGetMappedBlocks(out var address, out var positions,
                out int blockCount, out int capacity) && positions == IntPtr.Zero)
            {
                int size = 36 + blockCount * 128;
                int first = BeesFinishObservation(address, capacity, size);
                vector.BeesCommitMapped();
                return BeesObservationDescriptor(sensor, BeesObservationReference(first,size));
            }
            var values = vector.GetObservations();
            if (values.Count != BeesObservationWidth)
                return sensor.GetObservationProto(m_ObservationWriter);
            // The local inference owner can borrow the original dense
            // vectors. Do not scan and compact them just to expand them
            // again on the CPU. The compact encoder is only the bounded
            // overflow/remote fallback.
            var mapped = BeesStoreObservation(null, BeesObservationWidth * 4, values);
            if (mapped != null)
                return BeesObservationDescriptor(sensor, mapped);
            if (m_BeesObservationBytes == null)
            {
                m_BeesObservationBytes = new byte[BeesObservationHeader + BeesObservationBlocks * 128];
                m_BeesObservationBits = new int[32];
            }
            var bytes = m_BeesObservationBytes;
            var bits = m_BeesObservationBits;
            Array.Clear(bytes, 0, BeesObservationHeader);
            bytes[0] = 66; bytes[1] = 66; bytes[2] = 79; bytes[3] = 49; // BBO1
            int cursor = BeesObservationHeader;
            for (int block = 0; block < BeesObservationBlocks; block++)
            {
                int first = block * 32;
                int count = Math.Min(32, BeesObservationWidth - first);
                int occupied = 0;
                for (int i = 0; i < count; i++)
                {
                    int value = BitConverter.SingleToInt32Bits(values[first + i]);
                    bits[i] = value;
                    occupied |= value;
                }
                if (occupied == 0) continue;
                if (cursor + 128 >= BeesObservationWidth * 4)
                {
                    var dense = BeesStoreObservation(null, BeesObservationWidth * 4, values);
                    return dense == null ? sensor.GetObservationProto(m_ObservationWriter)
                        : BeesObservationDescriptor(sensor, dense);
                }
                bytes[4 + block / 8] |= (byte)(1 << (block % 8));
                for (int i = 0; i < 32; i++)
                {
                    uint value = i < count ? unchecked((uint)bits[i]) : 0;
                    bytes[cursor++] = (byte)value;
                    bytes[cursor++] = (byte)(value >> 8);
                    bytes[cursor++] = (byte)(value >> 16);
                    bytes[cursor++] = (byte)(value >> 24);
                }
            }
            return BeesObservationDescriptor(sensor,
                BeesStoreObservation(bytes, cursor) ?? ByteString.CopyFrom(bytes, 0, cursor));
        }
        private bool m_BeesArenaEnabled;

        internal void BeesArenaEnable() { m_BeesArenaEnabled = true; }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaExchangePending => m_BeesArenaFrame != null || m_BeesTaggedFrames.Count != 0;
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
            if (m_BeesArenaFrame != null)
                m_BeesArenaFrame.Call.ResponseAsync.GetAwaiter().GetResult();
            else if (m_BeesTaggedFrames.Count != 0)
            {
                // The caller found no runnable arena. Wake for whichever
                // exchange completes first, not a designated arena.
                // Read the wake counter before checking the readiness
                // markers. FUTEX_WAIT returns immediately if it changed.
                uint observed = m_BeesActionView == null ? 0 : m_BeesActionView.ReadUInt32(24);
                if (m_BeesMappedControl)
                {
                    foreach (var entry in m_BeesTaggedFrames)
                    {
                        var frame = entry.Value;
                        if (BeesTryReadMappedReply(frame) ||
                            BeesSharedActionsReady(entry.Key,frame))
                            return;
                    }
                    BeesWaitSharedProgress(observed,false);
                    return;
                }
                var pending = new List<System.Threading.Tasks.Task>();
                bool waitingForMemory = false;
                foreach (var entry in m_BeesTaggedFrames)
                {
                    var task = entry.Value.Call.ResponseAsync;
                    if (!task.IsCompleted)
                    {
                        pending.Add(task);
                        continue;
                    }
                    if (task.Status != System.Threading.Tasks.TaskStatus.RanToCompletion ||
                        task.Result.UnityInput?.RlInput?.Command != CommandProto.Step ||
                        BeesSharedActionsReady(entry.Key, entry.Value))
                        return;
                    waitingForMemory = true;
                }
                if (waitingForMemory)
                    BeesWaitSharedProgress(observed, pending.Count != 0);
                else if (pending.Count != 0)
                    System.Threading.Tasks.Task.WhenAny(pending).GetAwaiter().GetResult();
            }
            else if (m_BeesResetArenas.Count == 0 ||
                m_BeesResetArenas.Count != m_BeesTaggedArenaCount)
                throw new InvalidOperationException("No outstanding exchange for stalled arenas.");
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaBeginExchange()
        {
            if (!m_IsOpen)
                throw new InvalidOperationException("Owned arena communicator closed.");
            if (m_BeesTaggedFrames.Count != 0 || m_BeesCaptureArena != -1 ||
                m_BeesArenaOutputs.Count != 0)
                throw new InvalidOperationException("Cannot mix legacy and tagged arena exchanges.");
            if (m_BeesArenaFrame != null || !m_NeedCommunicateThisStep)
                return false;
            ulong sequence = BeesArenaNextSequence;
            m_BeesArenaFrame = BeesArenaDetachFrame(null, 0, sequence);
            m_BeesArenaSentSequence = sequence;
            return true;
        }

        private void BeesArenaSaveOutput(BeesArenaOutput target)
        {
            target.Output = m_CurrentUnityRlOutput;
            target.Ids = m_OrderedAgentsRequestingDecisions;
            target.Pending = m_NeedCommunicateThisStep;
        }

        private void BeesArenaLoadOutput(BeesArenaOutput source)
        {
            m_CurrentUnityRlOutput = source.Output;
            m_OrderedAgentsRequestingDecisions = source.Ids;
            m_NeedCommunicateThisStep = source.Pending;
            // SubscribeBrain can introduce a behavior inside another
            // arena's scope. Existing buffers must gain that map entry
            // before any of their agents send observations.
            foreach (string name in m_BehaviorNames)
                if (!m_CurrentUnityRlOutput.AgentInfos.ContainsKey(name))
                    m_CurrentUnityRlOutput.AgentInfos.Add(name,
                        new UnityRLOutputProto.Types.ListAgentInfoProto());
        }

        private static void BeesArenaCaptureSideChannels(BeesArenaOutput output)
        {
            var bytes = SideChannelManager.GetSideChannelMessage();
            if (bytes.Length == 0) return;
            if (output.SideChannels == null)
                output.SideChannels = new System.IO.MemoryStream();
            output.SideChannels.Write(bytes, 0, bytes.Length);
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaConfigureTagged(int arenaCount)
        {
            if (arenaCount < 1 || arenaCount > 16 || m_BeesTaggedArenaCount != 0)
                throw new InvalidOperationException("Invalid tagged arena population.");
            m_BeesTaggedArenaCount = arenaCount;
            m_BeesCompactObservations = Academy.Instance.EnvironmentParameters.GetWithDefault(
                "bees_arena_compact_observations", 0f) == 1f;
            if (Academy.Instance.EnvironmentParameters.GetWithDefault("bees_arena_shared_actions", 0f) == 1f)
                BeesOpenActionMemory(arenaCount);
            if (Academy.Instance.EnvironmentParameters.GetWithDefault("bees_arena_mapped_control", 0f) == 1f)
            {
                if (m_BeesActionView == null)
                    throw new InvalidOperationException("Mapped control requires shared arena memory.");
                BeesOpenMappedControl(arenaCount);
            }
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaEnterScope(int arena)
        {
            if (arena < 0 || arena >= m_BeesTaggedArenaCount || m_BeesCaptureArena != -1 ||
                m_BeesArenaFrame != null || m_NeedCommunicateThisStep)
                throw new InvalidOperationException("Cannot enter arena scope with unowned output or a legacy exchange.");

            if (m_BeesGlobalOutput == null)
                m_BeesGlobalOutput = new BeesArenaOutput();
            BeesArenaSaveOutput(m_BeesGlobalOutput);
            BeesArenaCaptureSideChannels(m_BeesGlobalOutput);
            if (!m_BeesArenaOutputs.TryGetValue(arena, out var output))
            {
                output = new BeesArenaOutput();
                m_BeesArenaOutputs.Add(arena, output);
            }
            BeesArenaLoadOutput(output);
            m_BeesCaptureArena = arena;
        }

        [UnityEngine.Scripting.Preserve]
        public void BeesArenaLeaveScope()
        {
            if (m_BeesCaptureArena < 0)
                throw new InvalidOperationException("No active arena capture scope.");
            var output = m_BeesArenaOutputs[m_BeesCaptureArena];
            BeesArenaSaveOutput(output);
            BeesArenaCaptureSideChannels(output);
            BeesArenaLoadOutput(m_BeesGlobalOutput);
            m_BeesCaptureArena = -1;
        }

        // Called within the owning arena's main-thread capture scope.
        // Tagged transport activation requires negotiated process controls. 
        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaBeginTaggedExchange(int arena, ulong epoch, ulong boundary)
        {
            if (!m_IsOpen || m_BeesArenaFrame != null || m_BeesCaptureArena != arena)
                throw new InvalidOperationException("Tagged arena transport requires the matching capture scope.");
            if (arena < 0 || arena >= 16 || boundary == 0)
                throw new ArgumentOutOfRangeException("arena or boundary");
            if (m_BeesTaggedFrames.ContainsKey(arena))
                throw new InvalidOperationException("Arena already has an outstanding RPC.");
            var output = m_BeesArenaOutputs[arena];
            BeesArenaCaptureSideChannels(output);
            if (!m_NeedCommunicateThisStep &&
                (!output.PublishedObservations ||
                 output.SideChannels == null || output.SideChannels.Length == 0))
                return false;
            // Startup and reset admission require an actual agent frame.
            // Retain any early stats in this scope until that first frame;
            // after admission, terminal stats may travel without decisions.
            if (m_NeedCommunicateThisStep)
                output.PublishedObservations = true;
            Metadata headers = null;
            if (!m_BeesMappedControl)
            {
                var culture = System.Globalization.CultureInfo.InvariantCulture;
                headers = new Metadata
                {
                    { "bees-arena-protocol", "1" },
                    { "bees-arena-id", arena.ToString(culture) },
                    { "bees-arena-epoch", epoch.ToString(culture) },
                    { "bees-arena-boundary", boundary.ToString(culture) }
                };
            }
            m_BeesTaggedFrames.Add(arena, BeesArenaDetachFrame(headers, epoch, boundary,arena));
            return true;
        }

        private BeesArenaFrame BeesArenaDetachFrame(Metadata headers, ulong epoch, ulong boundary, int arena = -1)
        {
            var output = m_CurrentUnityRlOutput;
            var specs = GetTempUnityRlInitializationOutput();
            if (arena < 0)
                output.SideChannel = ByteString.CopyFrom(SideChannelManager.GetSideChannelMessage());
            else
            {
                var captured = m_BeesArenaOutputs[m_BeesCaptureArena];
                // Global startup/diagnostic messages travel once, before
                // the scoped messages, without mixing other arenas' data.
                var global = m_BeesGlobalOutput.SideChannels;
                var local = captured.SideChannels;
                if (global != null && global.Length != 0)
                {
                    if (local != null)
                    {
                        local.Position = 0;
                        local.CopyTo(global);
                    }
                    output.SideChannel = ByteString.CopyFrom(global.GetBuffer(), 0, checked((int)global.Length));
                    global.SetLength(0);
                }
                else if (local != null)
                    output.SideChannel = ByteString.CopyFrom(local.GetBuffer(), 0, checked((int)local.Length));
                if (local != null) local.SetLength(0);
                captured.SharedObservationCursor = 0;
            }
            var message = new UnityOutputProto { RlOutput = output };
            if (specs != null)
                message.RlInitializationOutput = specs;

            // Detach, do not clone, the serialized observation frame.
            var next = new UnityRLOutputProto();
            foreach (string name in m_BehaviorNames)
                next.AgentInfos.Add(name, new UnityRLOutputProto.Types.ListAgentInfoProto());
            var ids = m_OrderedAgentsRequestingDecisions;
            m_OrderedAgentsRequestingDecisions = new Dictionary<string, List<int>>();
            m_CurrentUnityRlOutput = next;
            m_NeedCommunicateThisStep = false;
            var request = WrapMessage(message, 200);
            AsyncUnaryCall<UnityMessageProto> call = null;
            if (arena >= 0 && m_BeesMappedControl)
                BeesPublishMappedRequest(arena,epoch,boundary,request);
            else
                call = m_Client.ExchangeAsync(request, headers);
            return new BeesArenaFrame(ids, specs, call, epoch, boundary,arena);
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaPollExchange()
        {
            if (m_BeesTaggedArenaCount != 0)
            {
                if (m_BeesResetArenas.Count != m_BeesTaggedArenaCount)
                    return false;
                if (m_BeesCaptureArena != -1 || m_BeesTaggedFrames.Count != 0)
                    throw new InvalidOperationException("Tagged reset must occur between arena sweeps.");
                // All arenas are parked. Apply process-wide controls and
                // reset exactly once, never from an arena capture scope.
                if (m_BeesMappedControl)
                    BeesApplyMappedControls();
                else
                    BeesArenaApplyControls(m_BeesResetReply);
                m_BeesResetReply = null;
                m_BeesResetArenas.Clear();
                foreach (var output in m_BeesArenaOutputs.Values)
                    output.IndexedObservationView?.Dispose();
                m_BeesArenaOutputs.Clear();
                m_BeesGlobalOutput = null;
                m_LastActionsReceived.Clear();
                foreach (var list in m_CurrentUnityRlOutput.AgentInfos.Values)
                    list.Value.Clear();
                m_OrderedAgentsRequestingDecisions.Clear();
                m_NeedCommunicateThisStep = false;
                SideChannelManager.GetSideChannelMessage();
                SendCommandEvent(CommandProto.Reset);
                // Reset callbacks may retire old agents. These records
                // belong to the invalidated epoch, not the new rollout.
                foreach (var list in m_CurrentUnityRlOutput.AgentInfos.Values)
                    list.Value.Clear();
                m_OrderedAgentsRequestingDecisions.Clear();
                m_LastActionsReceived.Clear();
                m_NeedCommunicateThisStep = false;
                SideChannelManager.GetSideChannelMessage();
                m_BeesArenaResetSequence = checked(m_BeesArenaResetSequence + 1);
                return true;
            }
            if (m_BeesArenaFrame == null || !m_BeesArenaFrame.Call.ResponseAsync.IsCompleted)
                return false;
            var frame = m_BeesArenaFrame;
            m_BeesArenaFrame = null;
            var input = BeesArenaReadReply(frame).UnityInput.RlInput;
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

            UpdateSentActionSpec(frame.Specs);
            UpdateEnvironmentWithInput(input);
            if (input.Command != CommandProto.Reset)
                BeesArenaApplyFrameActions(frame, input);
            m_BeesArenaCompletedSequence = frame.Boundary;
            return true;
        }

        [UnityEngine.Scripting.Preserve]
        public bool BeesArenaTryCompleteTaggedExchange(int arena, ulong epoch, ulong boundary)
        {
            if (m_BeesCaptureArena == arena && m_BeesResetArenas.Contains(arena))
                return false;
            if (m_BeesCaptureArena != arena ||
                !m_BeesTaggedFrames.TryGetValue(arena, out var frame) ||
                frame.Epoch != epoch || frame.Boundary != boundary)
                throw new InvalidOperationException("Missing matching tagged arena RPC.");
            if (frame.Call == null)
            {
                // No STEP reply exists on the mapped path. RESET alone
                // uses the reply slot; actions release directly by sequence.
                if (!BeesTryReadMappedReply(frame))
                {
                    if (!BeesSharedActionsReady(arena,frame)) return false;
                    if (m_BeesResetArenas.Count != 0)
                        throw new InvalidOperationException("Unexpected mapped action during reset.");
                    m_BeesTaggedFrames.Remove(arena);
                    BeesApplyMappedControls();
                    BeesApplySharedActions(arena,frame);
                    UpdateSentActionSpec(frame.Specs);
                    return true;
                }
            }
            else
            {
                if (!frame.Call.ResponseAsync.IsCompleted)
                    return false;
                if (frame.Call.ResponseAsync.Status == System.Threading.Tasks.TaskStatus.RanToCompletion &&
                    frame.Call.ResponseAsync.Result.UnityInput?.RlInput?.Command == CommandProto.Step &&
                    !BeesSharedActionsReady(arena, frame))
                    return false;
            }
            m_BeesTaggedFrames.Remove(arena);
            var response = BeesArenaReadReply(frame);
            var input = response.UnityInput.RlInput;
            if (input.Command == CommandProto.Reset)
            {
                // RESET acknowledges the observation but never supplies
                // actions. Keep this arena parked until all replies arrive.
                if (epoch != m_BeesArenaResetSequence || !m_BeesResetArenas.Add(arena))
                    throw new InvalidOperationException("Invalid tagged reset acknowledgement.");
                if (m_BeesResetReply != null &&
                    (m_BeesResetReply.Header.Message != response.Header.Message ||
                     !m_BeesResetReply.UnityInput.RlInput.SideChannel.Equals(input.SideChannel)))
                    throw new InvalidOperationException("Inconsistent tagged reset controls.");
                m_BeesResetReply = response;
                UpdateSentActionSpec(frame.Specs);
                return false;
            }
            if (input.Command != CommandProto.Step || m_BeesResetArenas.Count != 0)
                throw new InvalidOperationException("Unexpected action during tagged reset.");
            BeesArenaApplyControls(response);
            if (m_BeesActionView != null)
                BeesApplySharedActions(arena, frame);
            else
                BeesArenaApplyFrameActions(frame, input);
            UpdateSentActionSpec(frame.Specs);
            return true;
        }

        // The reply carries the unacknowledged control suffix. Apply each
        // serial exactly once, including sampler initialization, even if a
        // newer arena reply completes before an older one.
        private void BeesArenaApplyControls(UnityMessageProto response)
        {
            var input = response.UnityInput.RlInput;
            if (input.SideChannel.Length == 0)
            {
                if (response.Header.Message.Length != 0)
                    throw new InvalidOperationException("Empty tagged control publication.");
                // Stock ML-Agents flushes messages cached before their
                // receiving channel was registered even on an empty reply.
                SideChannelManager.ProcessSideChannelData(Array.Empty<byte>());
                return;
            }
            var descriptor = response.Header.Message.Split(':');
            var culture = System.Globalization.CultureInfo.InvariantCulture;
            if (descriptor.Length != 2 || !ulong.TryParse(descriptor[0],
                System.Globalization.NumberStyles.None, culture, out ulong serial) || serial == 0)
                throw new InvalidOperationException("Invalid tagged control serial.");
            var bytes = input.SideChannel.ToByteArray();
            int offset = 0;
            foreach (string field in descriptor[1].Split(','))
            {
                if (!int.TryParse(field, System.Globalization.NumberStyles.None,
                    culture, out int length) || length <= 0 || length > bytes.Length - offset)
                    throw new InvalidOperationException("Invalid tagged control payload length.");
                if (serial > m_BeesControlSerial)
                {
                    if (serial != checked(m_BeesControlSerial + 1))
                        throw new InvalidOperationException("Missing tagged control publication.");
                    var message = new byte[length];
                    Array.Copy(bytes, offset, message, 0, length);
                    SideChannelManager.ProcessSideChannelData(message);
                    m_BeesControlSerial = serial;
                }
                offset += length;
                serial = checked(serial + 1);
            }
            if (offset != bytes.Length)
                throw new InvalidOperationException("Trailing tagged control bytes.");
        }

        private static UnityMessageProto BeesArenaReadReply(BeesArenaFrame frame)
        {
            UnityMessageProto response;
            if (frame.Call == null)
                response = frame.MappedReply;
            else
            {
                try { response = frame.Call.ResponseAsync.GetAwaiter().GetResult(); }
                finally { frame.Call.Dispose(); }
            }
            if (response.Header.Status != 200 || response.UnityInput?.RlInput == null)
                throw new InvalidOperationException("Owned arena RPC returned no valid input.");
            return response;
        }

        private void BeesArenaApplyFrameActions(BeesArenaFrame frame, UnityRLInputProto input)
        {
            // Validate every identity before writing any action.
            foreach (var entry in frame.Ids)
            {
                if (entry.Value.Count == 0) continue;
                if (!input.AgentActions.TryGetValue(entry.Key, out var actionList) ||
                    actionList.Value.Count != entry.Value.Count)
                    throw new InvalidOperationException("Owned arena RPC action count mismatch: " + entry.Key);
                if (!m_LastActionsReceived.TryGetValue(entry.Key, out var stored))
                    throw new InvalidOperationException("Owned arena action identity expired.");
                foreach (int id in entry.Value)
                    if (!stored.ContainsKey(id))
                        throw new InvalidOperationException("Owned arena action identity expired.");
            }
            foreach (var entry in frame.Ids)
            {
                if (entry.Value.Count == 0) continue;
                var actions = input.AgentActions[entry.Key].ToAgentActionList();
                for (int i = 0; i < entry.Value.Count; i++)
                    m_LastActionsReceived[entry.Key][entry.Value[i]] = actions[i];
            }
        }
`;
function verifyOriginal(original) {
    for(const [name,expected] of Object.entries(SOURCES)) {
        if(typeof original[name]!=='string'||sha(Buffer.from(original[name]))!==expected)
            throw Error('Unsupported ML-Agents original source: '+name);
    }
    return original;
}

function readOriginal(directory) {
    const original={};
    for(const name of Object.keys(SOURCES))
        original[name]=fs.readFileSync(path.join(directory,name),'utf8');
    return verifyOriginal(original);
}

// Migration of previously owned embedded packages whose project cache has
// disappeared. Reverse only our known edits, then require the exact pinned
// vendor bytes. Never accept a guessed or partially reconstructed source.
function recoverOriginal(directory) {
    const agent='Runtime/Agent.cs', academy='Runtime/Academy.cs';
    const rpc='Runtime/Communicator/RpcCommunicator.cs';
    const original={};
    for(const name of Object.keys(SOURCES))
        original[name]=fs.readFileSync(path.join(directory,name),'utf8');
    function undo(name,added,prior='') {
        if(original[name].split(added).length!==2)
            throw Error('Cannot recover embedded ML-Agents source: '+name);
        original[name]=original[name].replace(added,prior);
    }
    function removeBlock(name,begin,end) {
        const source=original[name];
        const first=source.indexOf(begin);
        if(first<0||source.split(begin).length!==2||source.split(end).length!==2)
            throw Error('Cannot recover embedded source block: '+name);
        const last=source.indexOf(end,first);
        if(last<0)throw Error('Invalid embedded source block boundary: '+name);
        original[name]=source.slice(0,first)+source.slice(last);
    }
    const vectorStart='\n        // Only the explicitly opted-in Bees 7743-float sensor uses this\n';
    if(original[VECTOR_PATH].includes(vectorStart)) {
        removeBlock(VECTOR_PATH,vectorStart,'        void Clear()\n');
        for(const [before,after] of VECTOR_EDITS)undo(VECTOR_PATH,after,before);
    }
    const unsafeAssembly='"allowUnsafeCode": true';
    if(original[ASSEMBLY_PATH].includes(unsafeAssembly))
        undo(ASSEMBLY_PATH,unsafeAssembly,'"allowUnsafeCode": false');
    removeBlock(agent,'\n        // Bees: use the existing Agent lifecycle, including reward reset,\n',
                '        void SendInfo()\n');
    const mappedCollect='BeesCollectMappedObservations();';
    if(original[agent].includes(mappedCollect)) {
        if(original[agent].split(mappedCollect).length!==3)
            throw Error('Cannot recover remote observation call sites.');
        original[agent]=original[agent].replaceAll(mappedCollect,'CollectObservations(collectObservationsSensor);');
    }
    undo(academy,ACADEMY+'\n');
    const starts=[
        '\n        // Exactly one outstanding unary exchange for the existing Python\n',
        '\n        // Each RPC owns its detached observation frame and ordered action\n',
    ];
    const start=starts.find(prefix=>original[rpc].includes(prefix));
    const end='        public void DecideBatch()\n';
    if(!start||original[rpc].split(start).length!==2||original[rpc].split(end).length!==2)
        throw Error('Cannot recover embedded ML-Agents RPC adapter.');
    const first=original[rpc].indexOf(start);
    const last=original[rpc].indexOf(end,first);
    if(last<0)throw Error('Invalid embedded ML-Agents RPC adapter boundaries.');
    original[rpc]=original[rpc].slice(0,first)+original[rpc].slice(last);
    undo(rpc,'public void DecideBatch()\n        {\n            if (m_BeesArenaEnabled) return;',
        'public void DecideBatch()\n        {');
    const dispose='public void Dispose()\n        {';
    const legacy=dispose+'\n            if (m_BeesArenaCall != null)\n            {\n                m_BeesArenaCall.Dispose();\n                m_BeesArenaCall = null;\n                m_IsOpen = false;\n            }';
    const tagged=dispose+'\n            if (BeesArenaExchangePending)\n            {\n                m_BeesArenaFrame?.Call.Dispose();\n                m_BeesArenaFrame = null;\n                foreach (var frame in m_BeesTaggedFrames.Values) frame.Call.Dispose();\n                m_BeesTaggedFrames.Clear();\n                m_IsOpen = false;\n            }';
    const shared=tagged+'\n            m_BeesActionView?.Dispose();\n            m_BeesActionMemory?.Dispose();';
    const mapped=shared.replace('frame.Call.Dispose();','frame.Call?.Dispose();').replace('m_BeesActionView?.Dispose();','BeesCloseMappedControl();\n            m_BeesActionView?.Dispose();');
    undo(rpc,original[rpc].includes(legacy)?legacy:original[rpc].includes(mapped)?mapped:original[rpc].includes(shared)?shared:tagged,dispose);
    const capture='if (!BeesCaptureMappedAgent(behaviorName, info, sensors))\n            using (TimerStack.Instance.Scoped("AgentInfo.ToProto"))';
    if(original[rpc].includes(capture)) {
        undo(rpc,capture,'using (TimerStack.Instance.Scoped("AgentInfo.ToProto"))');
        undo(rpc,'m_CurrentUnityRlOutput.AgentInfos[behaviorName].Value.Add(agentInfoProto);\n                BeesCaptureVendorAgent(behaviorName);','m_CurrentUnityRlOutput.AgentInfos[behaviorName].Value.Add(agentInfoProto);');
    }
    const compact='var obsProto = BeesArenaObservation(sensor);';
    if(original[rpc].includes(compact))
        undo(rpc,compact,'var obsProto = sensor.GetObservationProto(m_ObservationWriter);');
    return verifyOriginal(original);
}

function patchSources(directory) {
    return patchOriginal(readOriginal(directory));
}

function patchOriginal(original) {
    verifyOriginal(original);
    const rpc=original['Runtime/Communicator/RpcCommunicator.cs'];
    const observationAnchor='var obsProto = sensor.GetObservationProto(m_ObservationWriter);';
    if(rpc.split(observationAnchor).length!==2)
        throw Error('ML-Agents sensor serialization anchor changed.');
    const agent=original['Runtime/Agent.cs'];
    const collect='CollectObservations(collectObservationsSensor);';
    if(agent.split(collect).length!==3)throw Error('ML-Agents observation call sites changed.');
    const asm=original[ASSEMBLY_PATH];
    if(asm.split('"allowUnsafeCode": false').length!==2)
        throw Error('ML-Agents assembly unsafe-code setting changed.');
    return {
        [ASSEMBLY_PATH]:asm.replace('"allowUnsafeCode": false','"allowUnsafeCode": true'),
        [VECTOR_PATH]:patchVector(original[VECTOR_PATH]),
        'Runtime/Agent.cs':insert(agent.replaceAll(collect,'BeesCollectMappedObservations();'),'        void SendInfo()\n',AGENT),
        'Runtime/Academy.cs':insert(original['Runtime/Academy.cs'],'        public void EnvironmentStep()\n',ACADEMY),
        'Runtime/Communicator/RpcCommunicator.cs':insert(rpc.replace(observationAnchor,'var obsProto = BeesArenaObservation(sensor);')
            .replace('using (TimerStack.Instance.Scoped("AgentInfo.ToProto"))','if (!BeesCaptureMappedAgent(behaviorName, info, sensors))\n            using (TimerStack.Instance.Scoped("AgentInfo.ToProto"))')
            .replace('m_CurrentUnityRlOutput.AgentInfos[behaviorName].Value.Add(agentInfoProto);','m_CurrentUnityRlOutput.AgentInfos[behaviorName].Value.Add(agentInfoProto);\n                BeesCaptureVendorAgent(behaviorName);'),'        public void DecideBatch()\n',RPC)
            .replace('public void DecideBatch()\n        {','public void DecideBatch()\n        {\n            if (m_BeesArenaEnabled) return;')
            .replace('public void Dispose()\n        {','public void Dispose()\n        {\n            if (BeesArenaExchangePending)\n            {\n                m_BeesArenaFrame?.Call.Dispose();\n                m_BeesArenaFrame = null;\n                foreach (var frame in m_BeesTaggedFrames.Values) frame.Call?.Dispose();\n                m_BeesTaggedFrames.Clear();\n                m_IsOpen = false;\n            }\n            BeesCloseMappedControl();\n            m_BeesActionView?.Dispose();\n            m_BeesActionMemory?.Dispose();'),
    };
}
function prepare(project) {
    const packages=path.join(project,'Packages');
    const destination=path.join(packages,PACKAGE);
    const marker=path.join(destination,'.bees-arena-patch.json');
    const patchIdentity=sha(fs.readFileSync(__filename));
    const existing=fs.existsSync(destination);
    let record;
    if(existing) {
        if(!fs.existsSync(marker))throw Error('Refusing to replace an existing unowned embedded ML-Agents package.');
        record=JSON.parse(fs.readFileSync(marker,'utf8'));
        if(record.version!==VERSION||!record.files)
            throw Error('Embedded Bees ML-Agents package ownership/version differs.');
        for(const name of Object.keys(SOURCES)) {
            // Older owned embeddings left VectorSensor untouched.
            const expected=record.files[name] || ([VECTOR_PATH,ASSEMBLY_PATH].includes(name)?SOURCES[name]:null);
            if(sha(fs.readFileSync(path.join(destination,name)))!==expected)
                throw Error('Embedded ML-Agents source changed: '+name);
        }
        if(record.patch===patchIdentity)return destination;
    }
    let original, source;
    if(existing) {
        source=destination;
        // Keep the original source files in our ownership record
        // so future updates are independent of Unity's transient cache.
        original=record.original?verifyOriginal({...record.original,
            [VECTOR_PATH]:record.original[VECTOR_PATH] ?? fs.readFileSync(path.join(destination,VECTOR_PATH),'utf8'),
            [ASSEMBLY_PATH]:record.original[ASSEMBLY_PATH] ?? fs.readFileSync(path.join(destination,ASSEMBLY_PATH),'utf8')
        }):recoverOriginal(destination);
    } else {
        const cache=path.join(project,'Library','PackageCache');
        const candidates=(fs.existsSync(cache)?fs.readdirSync(cache):[])
            .filter(n=>n.startsWith(PACKAGE+'@')).map(n=>path.join(cache,n))
            .filter(n=>fs.existsSync(path.join(n,'package.json'))&&
                JSON.parse(fs.readFileSync(path.join(n,'package.json'),'utf8')).version===VERSION);
        if(candidates.length!==1)throw Error('Expected exactly one installed ML-Agents '+VERSION+' package for first embedding.');
        source=candidates[0];
        original=readOriginal(source);
    }
    const patched=patchOriginal(original);
    const temp=fs.mkdtempSync(path.join(packages,'.bees-mlagents-'));
    let backup=null;
    try {
        // Preserve every unmodified embedded file when advancing our
        // adapter. Only regenerate the owned sources from the
        // hash-pinned original package, never patch an already patched file.
        fs.cpSync(source,temp,{recursive:true});
        const files={};
        for(const [name,source] of Object.entries(patched)) {
            fs.chmodSync(path.join(temp,name),0o644);
            fs.writeFileSync(path.join(temp,name),source);
            files[name]=sha(Buffer.from(source));
        }
        fs.writeFileSync(path.join(temp,'.bees-arena-patch.json'),JSON.stringify({version:VERSION,patch:patchIdentity,files,original})+'\n');
        if(existing) {
            backup=fs.mkdtempSync(path.join(packages,'.bees-mlagents-previous-'));
            fs.renameSync(destination,path.join(backup,PACKAGE));
        }
        try { fs.renameSync(temp,destination); }
        catch(error) {
            if(backup!==null)fs.renameSync(path.join(backup,PACKAGE),destination);
            throw error;
        }
    } catch(error) {
        fs.rmSync(temp,{recursive:true,force:true});
        if(backup!==null&&fs.existsSync(destination))
            fs.rmSync(backup,{recursive:true,force:true});
        throw error;
    }
    if(backup!==null)fs.rmSync(backup,{recursive:true,force:true});
    return destination;
}
module.exports={prepare,patchSources};
if(require.main===module) {
    const project=path.resolve(process.argv[2]||path.join(__dirname,'../..'));
    console.log(prepare(project));
}
