'use strict';

const crypto=require('node:crypto');
const PREFIX='bees_raw_';
const ratios={
    bee_win_rate:['bee_wins','episodes','ratio'],
    human_win_rate:['human_wins','episodes','ratio'],
    draw_rate:['draw_count','episodes','ratio'],
    timeout_rate:['timeout_count','episodes','ratio'],
    mean_episode_duration_seconds:['duration_sum','episodes','seconds'],
};
const counts={training_completed_episodes:'episodes',
    bee_wins:'bee_wins',human_wins:'human_wins',
    bee_losses:'human_wins',human_losses:'bee_wins',
    draw_count:'draw_count',timeout_count:'timeout_count'};
for(const side of ['bee','human']) {
    counts[side+'_total_deaths']=side+'_total_deaths';
    for(const cause of ['enemy','friendly_fire','static_obstacle_wall','collision_asteroid','self','other']) {
        const key=side+'_'+cause+'_deaths';
        counts[key]=key;
        ratios[side+'_'+cause+'_death_share']=[key,side+'_total_deaths','ratio'];
    }
    counts[side+'_shots']=side+'_shots';
    counts[side+'_hits']=side+'_hits';
    counts[side+'_completed_shots']=side+'_miss_samples';
    counts[side+'_missed_shots']=side+'_miss_sum';
    counts[side+'_near_misses']=side+'_near_miss_sum';
    counts[side+'_aim_samples']=side+'_aim_error_samples';
    counts[side+'_requested_aim_samples']=side+'_requested_aim_error_samples';
    for(const [name,[n,d,unit]] of Object.entries({
        shots_per_episode:['shots','shot_episodes','scalar'],
        hit_rate:['hits','hit_shots','ratio'],
        miss_rate:['miss_sum','miss_samples','ratio'],
        near_miss_rate:['near_miss_sum','near_miss_samples','ratio'],
        mean_aim_error_deg:['aim_error_sum','aim_error_samples','scalar'],
        aim_within_5_rate:['aim_within_5_sum','aim_within_5_samples','ratio'],
        turret_alignment_rate:['alignment_sum','alignment_samples','ratio'],
        mean_first_fire_distance:['first_fire_distance_sum','first_fire_distance_samples','scalar'],
        mean_first_hit_distance:['first_hit_distance_sum','first_hit_distance_samples','scalar'],
        mean_shot_distance:['shot_distance_sum','shot_distance_samples','scalar'],
        mean_intercept_error_deg:['intercept_error_sum','intercept_error_samples','scalar'],
        intercept_within_5_rate:['intercept_within_5_sum','intercept_within_5_samples','ratio'],
        no_reachable_center_intercept_rate:['no_reachable_intercept_sum','no_reachable_intercept_samples','ratio'],
        known_enemy_aim_change_rate:['known_enemy_aim_change_sum','known_enemy_aim_change_samples','ratio'],
        held_aim_rate:['held_aim_sum','held_aim_samples','ratio'],
        known_enemy_rate:['known_enemy_sum','known_enemy_samples','ratio'],
        mean_requested_aim_error_deg:['requested_aim_error_sum','requested_aim_error_samples','scalar'],
        requested_aim_within_5_rate:['requested_aim_within_5_sum','requested_aim_within_5_samples','ratio'],
        requested_aim_within_15_rate:['requested_aim_within_15_sum','requested_aim_within_15_samples','ratio'],
        requested_aim_within_30_rate:['requested_aim_within_30_sum','requested_aim_within_30_samples','ratio'],
        nearest_known_enemy_within_nominal_range_rate:['nearest_known_enemy_within_range_sum','nearest_known_enemy_within_range_samples','ratio'],
    }))ratios[side+'_'+name]=[side+'_'+n,side+'_'+d,unit];
}
const SHIP_TYPES=["barge","beacon","beehive","bumblebee","carpenterbee","carrier","cruiser","dreadnought","drone","factory","firebarge","flagship","frigate","gunship","honeybee","hornet","leafcutter","queen","scout","striker","warpgate","wasp","yellowjacket","humantarget"];
const SHIP_TYPE_METRICS=[];
for(const side of ['bee','human'])for(const type of SHIP_TYPES) {
    const prefix=side+'_ship_'+type+'_';
    for(const name of ['ships','survivors','shots','hits','completed_shots','near_misses','damage_dealt','damage_received','matches','wins']) {
        counts[prefix+name]=prefix+name;
        SHIP_TYPE_METRICS.push(prefix+name);
    }
    for(const [name,n,d,unit] of [
        ['hit_rate','hits','shots','ratio'],['near_miss_rate','near_misses','completed_shots','ratio'],
        ['survival_rate','survivors','ships','ratio'],['mean_observed_lifetime_seconds','lifetime_sum','ships','seconds'],
        ['win_rate','wins','matches','ratio'],['mean_aim_error_deg','aim_error_sum','aim_samples','scalar'],
    ]) {
        ratios[prefix+name]=[prefix+n,prefix+d,unit];
        SHIP_TYPE_METRICS.push(prefix+name);
    }
}
const isShipRaw=key=>/^(bee|human)_ship_/.test(key)&&!key.endsWith('_type_episodes');
const RAW_KEYS=new Set(['epoch','bee_ship_type_episodes','human_ship_type_episodes',...Object.values(counts),
    ...Object.values(ratios).flatMap(([n,d])=>[n,d])]);
const GAMEPLAY_METRICS=Object.freeze([...Object.keys(ratios),...Object.keys(counts)]);
const GAMEPLAY_METRIC_KEYS=new Set(GAMEPLAY_METRICS);
// Single launch-level bitmask matching RlEpisodeLogCategory in Unity.
// Bit 7 enables completed-episode records; lower bits select categories.
// All presently supported gameplay metrics derive from outcome, combat
// or aim/policy fields. A loss is an opposing win, excluding draws/timeouts.
function gameplayLoggingMask(selection=null) {
    // Preserve the existing default cost; ship metrics are explicitly selected.
    const selected=selection===null?GAMEPLAY_METRICS.filter(name=>!SHIP_TYPE_METRICS.includes(name)):selection;
    if(!Array.isArray(selected)||selected.some(name=>typeof name!=='string'))
        throw Error('Invalid Bees metric selection.');
    let mask=0;
    for(const name of selected) {
        if(!GAMEPLAY_METRICS.includes(name))continue;
        mask|=128;
        if(SHIP_TYPE_METRICS.includes(name)){mask|=256;continue;}
        const metric=name.replace(/^(bee|human)_/,'');
        if(/^(shots|hits|hit_rate|miss|near_miss|completed_shots|missed_shots)/.test(metric)||
            /_(?:deaths|death_share)$/.test(metric))
            mask|=1; // Combat.
        else if(!['wins','losses','win_rate','draw_rate','timeout_rate','draw_count',
                  'timeout_count','mean_episode_duration_seconds','training_completed_episodes'].includes(metric)) {
            mask|=2; // Aim, including intercept/range measurements.
            if(/requested|known_enemy|held_aim/.test(metric))mask|=64;
        }
    }
    return mask;
}
function gameplayMetrics(metrics) {
    return Object.fromEntries([...RAW_KEYS].filter(key=>metrics?.[PREFIX+key])
        .map(key=>[PREFIX+key,metrics[PREFIX+key]]));
}
function withoutRaw(metrics) {
    return Object.fromEntries(Object.entries(metrics||{}).filter(([key])=>!key.startsWith(PREFIX)));
}
// Pool only a complete set of source snapshots; the epoch identifies the
// exact dispatch/reader set. Missing optional counters stay missing, not zero.
function pooledGameplayMetrics(sources,expected) {
    if(sources.length!==expected||sources.some(s=>
        !s.metrics?.bees_raw_epoch||!s.metrics?.bees_raw_episodes))return {};
    const epoch=parseInt(crypto.createHash('sha256').update(JSON.stringify(
        sources.map(s=>[s.id,s.metrics.bees_raw_epoch.value]).sort((a,b)=>a[0].localeCompare(b[0]))
    )).digest('hex').slice(0,9),16);
    const result={bees_raw_epoch:{value:epoch,unit:'count'}};
    for(const key of RAW_KEYS) {
        if(key==='epoch')continue;
        const name=PREFIX+key;
        const values=sources.map(s=>s.metrics[name]);
        const present=values.filter(Boolean);
        if(!present.length||present.some(v=>v.unit!==present[0].unit))continue;
        // A worker without completed episodes contributes a genuine zero.
        if(values.some((v,i)=>!v&&sources[i].metrics.bees_raw_episodes.value>0&&
            !(isShipRaw(key)&&sources[i].metrics[PREFIX+key.split('_')[0]+'_ship_type_episodes'])))continue;
        result[name]={value:present.reduce((sum,v)=>sum+v.value,0),unit:present[0].unit};
    }
    return result;
}
// Use cumulative counters at retained chart boundaries. Coalescing or
// decimating chart points therefore never discards completed episodes.
function intervalMetrics(current,previous=null) {
    if(!current.bees_raw_epoch||!current.bees_raw_episodes)return {metrics:{},weights:{}};
    const reset=previous&&current.bees_raw_epoch.value!==previous.bees_raw_epoch?.value;
    const rollback=previous&&Object.entries(current).some(([key,v])=>
        key!==PREFIX+'epoch'&&previous[key]&&v.value<previous[key].value);
    const metrics={},weights={};
    const total=current.bees_raw_episodes.value;
    metrics.training_completed_episodes={value:total,unit:'count'};
    if(reset||rollback)return {metrics,weights,reset:true};
    const delta=key=>{
        const value=current[PREFIX+key];
        if(!value)return null;
        const old=previous?.[PREFIX+key];
        if(previous&&!old&&previous.bees_raw_episodes?.value>0&&
            !(isShipRaw(key)&&previous[PREFIX+key.split('_')[0]+'_ship_type_episodes']))return null;
        const n=value.value-(old?.value||0);
        return n>=0?n:null;
    };
    if(!(delta('episodes')>0))return {metrics,weights};
    for(const [key,raw] of Object.entries(counts)) {
        if(key==='training_completed_episodes')continue;
        const value=delta(raw);
        if(value!==null)metrics[key]={value,unit:'count'};
    }
    for(const [key,[n,d,unit]] of Object.entries(ratios)) {
        const numerator=delta(n),denominator=delta(d);
        if(numerator===null||!(denominator>0)||unit==='ratio'&&numerator>denominator)continue;
        metrics[key]={value:numerator/denominator,unit};
        weights[key]={numerator,denominator};
    }
    return {metrics,weights};
}
function withoutGameplay(metrics) {
    const result=withoutRaw(metrics);
    // Pre-correction rolling metrics remain in original archives but
    // are not comparable to disjoint interval observations.
    for(const key of Object.keys(result))if(GAMEPLAY_METRIC_KEYS.has(key)||
        key.startsWith('group_')||/^(?:bee|human)_/.test(key)||
        ['training_episode_window','draw_count','timeout_count'].includes(key))delete result[key];
    return result;
}
function chartGameplayPoints(points,cache=null) {
    let previous=null,previousPoint=null;
    return points.map(point=>{
        // Retained points are immutable. A coalesced or decimated point is a
        // new object; a different predecessor invalidates the interval.
        let item=cache?.get(point);
        if(!item||item.previousPoint!==previousPoint) {
            const current=gameplayMetrics(point.metrics);
            const metrics=withoutGameplay(point.metrics);
            let rendered={...point,metrics};
            if(current.bees_raw_epoch) {
                const result=intervalMetrics(current,previous);
                rendered={...point,metrics:{...metrics,...result.metrics},
                    metric_weights:result.weights,
                    break_before:point.break_before||Boolean(result.reset)};
            }
            item={previousPoint,current,rendered};
            cache?.set(point,item);
        }
        if(item.current.bees_raw_epoch) {
            previous=item.current;
            previousPoint=point;
        }
        return item.rendered;
    });
}
module.exports={GAMEPLAY_METRICS,SHIP_TYPE_METRICS,gameplayLoggingMask,gameplayMetrics,withoutRaw,withoutGameplay,pooledGameplayMetrics,intervalMetrics,chartGameplayPoints};
