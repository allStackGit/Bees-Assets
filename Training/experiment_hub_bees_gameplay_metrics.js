'use strict';

// Each reporter owns a bounded rolling window of completed Unity episodes.
// A distributed pool combines those windows, never unweighted worker rates.
const counts=['training_completed_episodes','training_episode_window',
    'bee_win_count','human_win_count','draw_count','timeout_count'];
const weighted={
    bee_win_rate:'training_episode_window',human_win_rate:'training_episode_window',
    draw_rate:'training_episode_window',timeout_rate:'training_episode_window',
    mean_episode_duration_seconds:'training_episode_window',
};
for(const side of ['bee','human']) {
    for(const name of ['shots','shot_episode_samples','hits','hit_sample_shots',
        'completed_shots','missed_shots','near_misses','aim_samples',
        'miss_rate_samples','near_miss_rate_samples','mean_aim_error_deg_samples',
        'aim_within_5_rate_samples','turret_alignment_rate_samples',
        'first_fire_distance_samples','first_hit_distance_samples','shot_distance_samples'])
        counts.push(side+'_'+name);
    for(const [name,denominator] of Object.entries({
        shots_per_episode:'shot_episode_samples',hit_rate:'hit_sample_shots',
        hits_per_shot:'hit_sample_shots',miss_rate:'miss_rate_samples',
        near_miss_rate:'near_miss_rate_samples',mean_aim_error_deg:'mean_aim_error_deg_samples',
        aim_within_5_rate:'aim_within_5_rate_samples',
        turret_alignment_rate:'turret_alignment_rate_samples',
        mean_first_fire_distance:'first_fire_distance_samples',
        mean_first_hit_distance:'first_hit_distance_samples',
        mean_shot_distance:'shot_distance_samples',
    }))weighted[side+'_'+name]=side+'_'+denominator;
}
const GAMEPLAY_METRICS=Object.freeze([...counts,...Object.keys(weighted)]);
const GROUP_METRICS=Object.freeze(['group_reporting_workers','group_expected_workers',
    ...GAMEPLAY_METRICS.map(key=>'group_'+key)]);
function gameplayMetrics(metrics) {
    return Object.fromEntries(GAMEPLAY_METRICS.filter(key=>metrics?.[key])
        .map(key=>[key,metrics[key]]));
}
function pooledGameplayMetrics(snapshots,expected) {
    const available=snapshots.filter(m=>m?.training_episode_window?.unit==='count'&&
        m.training_episode_window.value>0);
    const result={
        group_reporting_workers:{value:available.length,unit:'count'},
        group_expected_workers:{value:expected,unit:'count'},
    };
    // Do not silently substitute a partial fleet for the configured group.
    if(available.length!==expected)return result;
    for(const key of counts) {
        const values=available.map(m=>m[key]).filter(v=>v?.unit==='count');
        if(values.length)result['group_'+key]={value:values.reduce((sum,v)=>sum+v.value,0),unit:'count'};
    }
    for(const [key,denominator] of Object.entries(weighted)) {
        if(available.some(m=>m[denominator]?.value>0&&!m[key]))continue;
        const pairs=available.map(m=>[m[key],m[denominator]])
            .filter(([v,d])=>v&&d?.unit==='count'&&d.value>0);
        if(!pairs.length||pairs.some(([v])=>v.unit!==pairs[0][0].unit))continue;
        const total=pairs.reduce((sum,[,d])=>sum+d.value,0);
        result['group_'+key]={
            value:pairs.reduce((sum,[v,d])=>sum+v.value*d.value,0)/total,
            unit:pairs[0][0].unit,
        };
    }
    return result;
}
module.exports={GAMEPLAY_METRICS,GROUP_METRICS,gameplayMetrics,pooledGameplayMetrics};
