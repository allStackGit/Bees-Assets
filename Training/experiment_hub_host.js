'use strict';

const fs=require('node:fs');
const os=require('node:os');

// Read-only platform discovery, not an authority to start jobs.
// Detecting Linux cgroup v2 does NOT establish a delegated, writable cgroup,
// exclusive host ownership, or CPU/GPU isolation.
function inspectHost(osApi=os,fsApi=fs) {
    const platform=osApi.platform();
    let cgroupV2=false,controllers=[];
    if(platform==='linux') {
        try {
            const raw=fsApi.readFileSync('/sys/fs/cgroup/cgroup.controllers','utf8');
            if(typeof raw==='string'&&raw.length<=4096) {
                controllers=[...new Set(raw.trim().split(/\s+/)
                    .filter(name=>['cpu','memory','io','pids','cpuset'].includes(name)))];
                cgroupV2=true;
            }
        } catch {
            // Missing or inaccessible controller metadata is not proof of
            // isolation: treat it as unavailable.
        }
    }
    let reason;
    if(platform==='linux'&&cgroupV2)
        reason='Linux cgroup v2 detected, but delegation and process supervision are not installed.';
    else if(platform==='linux')
        reason='A usable Linux cgroup v2 hierarchy has not been identified.';
    else if(platform==='win32')
        reason='Windows Job Objects supervision backend is not installed.';
    else
        reason='No native process supervisor is installed for this platform.';
    return {
        protocol_version:1,platform,
        backend:'none',process_supervision:false,
        cpu_quota_enforced:false,memory_limit_enforced:false,
        gpu_isolation_enforced:false,
        cgroup_v2_detected:cgroupV2,
        cgroup_controllers:controllers,
        reason,
    };
}
// Report memory that can be supplied to a new process without relying on
// configured machine capacity. Linux MemAvailable includes reclaimable cache;
// os.freemem() alone excludes it. These are observations, not reservations.
function availableMemoryMb(osApi=os,fsApi=fs) {
    const total=typeof osApi.totalmem==='function'?osApi.totalmem():null;
    if(!Number.isSafeInteger(total)||total<=0)return null;
    let available=null;
    if(osApi.platform()==='linux') {
        try {
            const data=fsApi.readFileSync('/proc/meminfo','utf8');
            if(typeof data==='string'&&data.length<=16384) {
                const match=data.match(/^MemAvailable:\s+([0-9]+)\s+kB\s*$/m);
                if(match)available=Number(match[1])*1024;
            }
        }catch {
            // An inaccessible or malformed /proc value is not an estimate.
        }
    }
    if(available===null&&typeof osApi.freemem==='function')
        available=osApi.freemem();
    if(!Number.isSafeInteger(available)||available<0)return null;
    return Math.floor(Math.min(total,available)/1048576);
}
// Linux package energy only: never sum package and core/DRAM subdomains.
function readCpuPackages(osApi=os,fsApi=fs) {
    if(osApi.platform()!=='linux')return [];
    const path=require('node:path');
    const read=(file)=>{
        const value=fsApi.readFileSync(file,'utf8').trim();
        if(value.length>80)throw Error('Invalid energy sensor attribute.');
        return value;
    };
    const number=file=>{
        const value=read(file);
        if(!/^[0-9]{1,16}$/.test(value)||!Number.isSafeInteger(Number(value)))
            throw Error('Invalid energy counter.');
        return Number(value);
    };
    const entries=dir=>{
        try {
            const names=fsApi.readdirSync(dir);
            return names.length<=256?names:[];
        }catch{return [];}
    };
    const root='/sys/class/powercap';
    const domain=/^(?:intel|amd)-rapl:[0-9]{1,3}$/;
    let zones=entries(root).filter(n=>domain.test(n)).map(n=>path.join(root,n));
    if(!zones.length)for(const driver of ['intel-rapl','amd-rapl'])
        zones.push(...entries(path.join(root,driver)).filter(n=>domain.test(n))
            .map(n=>path.join(root,driver,n)));
    try {
        const packages=[];
        for(const zone of zones) {
            const name=read(path.join(zone,'name'));
            if(!/^package-[0-9]{1,3}$/.test(name))continue;
            const energy=number(path.join(zone,'energy_uj'));
            const range=number(path.join(zone,'max_energy_range_uj'));
            if(!range||energy>range)throw Error('Invalid energy range.');
            packages.push({id:'powercap-'+name,energy_uj:energy,max_energy_range_uj:range});
        }
        if(packages.length&&packages.length<=32&&new Set(packages.map(p=>p.id)).size===packages.length)
            return packages;
    }catch{ /* Unreadable package domains are unavailable, not zero. */ }
    // Optional AMD hwmon driver exposes accumulated microjoules by socket.
    // A decreasing counter without a known range is treated as discontinuous.
    try {
        const packages=[];
        for(const name of entries('/sys/class/hwmon').filter(n=>/^hwmon[0-9]{1,3}$/.test(n))) {
            const dir=path.join('/sys/class/hwmon',name);
            let driver;
            try{driver=read(path.join(dir,'name'));}catch{continue;}
            if(driver!=='amd_energy')continue;
            for(const attr of entries(dir).filter(n=>/^energy[0-9]{1,4}_label$/.test(n))) {
                const label=read(path.join(dir,attr));
                if(!/^Esocket[0-9]{1,3}$/.test(label))continue;
                packages.push({id:'amd-energy-socket-'+label.slice(7),
                    energy_uj:number(path.join(dir,attr.replace('_label','_input'))),
                    max_energy_range_uj:null});
            }
        }
        if(packages.length<=32&&new Set(packages.map(p=>p.id)).size===packages.length)
            return packages;
    }catch{ /* Optional, permission-dependent hardware telemetry. */ }
    return [];
}
module.exports={inspectHost,availableMemoryMb,readCpuPackages};
