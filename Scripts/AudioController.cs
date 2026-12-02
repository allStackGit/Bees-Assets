using Assets.Scripts.Levels;
using System.Collections;
using System.Collections.Generic;
using System.Linq;
using UnityEngine;

namespace Assets.Scripts
{
    public class AudioController : MonoBehaviour
    {
        private const int MaxConcurrentShipExplosions = 3;
        private readonly List<AudioSource> _playingShipExplosions = new List<AudioSource>();

        public void PlayShipExplosion(AudioSource source)
        {
            if (source == null || source.clip == null) return;
            _playingShipExplosions.RemoveAll(playing => playing == null || !playing.isPlaying);
            if (_playingShipExplosions.Contains(source) ||
                _playingShipExplosions.Count >= MaxConcurrentShipExplosions) return;
            source.Play();
            _playingShipExplosions.Add(source);
        }

        public AudioSource PlutoIntro;
        public AudioSource NeptuneIntro;
        public AudioSource UranusIntro;
        public AudioSource TitaniaIntro;

        public AudioSource PlutoLoop;
        public AudioSource NeptuneLoop;
        public AudioSource UranusLoop;
        public AudioSource TitaniaLoop;

        public AudioSource PlutoHumanLoop;
        public AudioSource NeptuneHumanLoop;
        public AudioSource UranusHumanLoop;

        public AudioSource PlutoBeesLoop;
        public AudioSource NeptuneBeesLoop;
        public AudioSource UranusBeesLoop;

        public float PlutoIntroLength;
        public float NeptuneIntroLength;
        public float UranusIntroLength;
        public float TitaniaIntroLength = 26.565216f;

        public AudioSource LocationIntro;
        //public AudioSource CarpenterBeeIntro;
        //public AudioSource HoneybeeIntro;
        //public AudioSource HornetIntro;
        //public AudioSource WaspIntro;

        public AudioSource LocationLoop;
        //public AudioSource CarpenterBeeLoop;
        //public AudioSource HoneybeeLoop;
        //public AudioSource HornetLoop;
        //public AudioSource WaspLoop;
        public AudioSource HumanLoop;
        public AudioSource BeesLoop;

        public AudioSource LightCannonSound;
        public AudioSource LightCannonSound2;
        public AudioSource SmallCannonSound;
        public AudioSource SmallCannonSound2;
        public AudioSource BigCannonSound;
        public AudioSource BigCannonSound2;
        public AudioSource BeamCannonSound;
        public AudioSource FlagshipLaserChargingSound;
        public AudioSource FlagshipLaserFiringSound;
        public AudioSource QueenCrownLaser;
        public AudioSource StrikerBombRelease;
        public AudioSource RocketFiring;
        public AudioSource BargeDetonationClick;

        public List<AudioSource> TinyShipExplosionSounds;
        public List<AudioSource> SmallShipExplosionSounds;
        public List<AudioSource> LargeShipExplosionSounds;

        public AudioSource EnteringWarpGateSound;
        public AudioSource WarpGateStartingSound;
        public AudioSource WarpGateLoopingSound;

        //public Dictionary<string, AudioSource> BeesIntros = new Dictionary<string, AudioSource>();
        //public Dictionary<string, AudioSource> BeesLoops = new Dictionary<string, AudioSource>();
        public Dictionary<ConfigData.WeaponSoundTypes, AudioSource[]> WeaponSounds = new Dictionary<ConfigData.WeaponSoundTypes, AudioSource[]>();
        public Dictionary<float, List<AudioSource>> ExplosionSounds = new Dictionary<float, List<AudioSource>>();
        public List<AudioSource> Loops = new List<AudioSource>();
        public List<AudioSource> Intros = new List<AudioSource>();

        public float IntroLength;
        public bool IntroEnded;
        public Level Level;

        private void Awake()
        {
            if (!global::RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime)
            {
                return;
            }

            AudioSource[] sources = GetComponentsInChildren<AudioSource>(true);
            for (int i = 0; i < sources.Length; i++)
            {
                sources[i].Stop();
            }
            gameObject.SetActive(false);
        }

        public void Setup(bool playMusic, Level level)
        {
            Level = level;

            WeaponSounds.Add(ConfigData.WeaponSoundTypes.LightCannon, new AudioSource[] { LightCannonSound, LightCannonSound2 });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.SmallLaser, new AudioSource[] { SmallCannonSound, SmallCannonSound2 });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.BigLaser, new AudioSource[] { BigCannonSound, BigCannonSound2 });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.BeamCannon, new AudioSource[] { BeamCannonSound });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.FlagshipLaser, new AudioSource[] { FlagshipLaserFiringSound });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.QueenLaser, new AudioSource[] { QueenCrownLaser });
            WeaponSounds.Add(ConfigData.WeaponSoundTypes.RocketLaunch, new AudioSource[] { RocketFiring });
        }
        public void SetupMusic()
        {
            if (global::RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime)
            {
                return;
            }

            IntroEnded = false;
            Intros.ForEach((source) =>
            {
                source.Stop();
            });
            Loops.ForEach((source) =>
            {
                source.Stop();
            });
            Intros.Clear();
            Loops.Clear();

            switch (Level.MapData.Location)
            {
                case ConfigData.Locations.Pluto:
                    LocationIntro = PlutoIntro;
                    LocationLoop = PlutoLoop;
                    HumanLoop = PlutoHumanLoop;
                    BeesLoop = PlutoBeesLoop;
                    IntroLength = PlutoIntroLength;
                    break;
                case ConfigData.Locations.Neptune:
                    LocationIntro = NeptuneIntro;
                    LocationLoop = NeptuneLoop;
                    HumanLoop = NeptuneHumanLoop;
                    BeesLoop = NeptuneBeesLoop;
                    IntroLength = NeptuneIntroLength;
                    break;
                case ConfigData.Locations.Uranus:
                    LocationIntro = UranusIntro;
                    LocationLoop = UranusLoop;
                    HumanLoop = UranusHumanLoop;
                    BeesLoop = UranusBeesLoop;
                    IntroLength = UranusIntroLength;
                    break;
                case ConfigData.Locations.Titania:
                    EnsureTitaniaMusicSources();
                    LocationIntro = TitaniaIntro;
                    LocationLoop = TitaniaLoop;
                    HumanLoop = null;
                    BeesLoop = null;
                    IntroLength = TitaniaIntro != null ? TitaniaIntro.clip.length : TitaniaIntroLength;
                    break;
            }

            AddIfPresent(Intros, LocationIntro);
            AddIfPresent(Loops, LocationLoop);
            AddIfPresent(Loops, HumanLoop);
            AddIfPresent(Loops, BeesLoop);

            PlayIntro(LocationIntro);
            PlayLoop(IntroLength, LocationLoop);
            PlayLoop(IntroLength, HumanLoop);
            PlayLoop(IntroLength, BeesLoop);

            Level.AddTimer(new ScaledTimer(IntroLength, EndIntro));
        }

        private void EnsureTitaniaMusicSources()
        {
            if (!TitaniaMusicBuilder.TryGetClips(out AudioClip introClip, out AudioClip loopClip))
            {
                TitaniaIntro = null;
                TitaniaLoop = null;
                return;
            }

            AudioSource template = PlutoLoop != null ? PlutoLoop : PlutoIntro;
            TitaniaIntro = EnsureMusicSource(TitaniaIntro, "Titania Intro", template);
            TitaniaLoop = EnsureMusicSource(TitaniaLoop, "Titania Loop", template);
            TitaniaIntro.clip = introClip;
            TitaniaIntro.loop = false;
            TitaniaLoop.clip = loopClip;
            TitaniaLoop.loop = true;
            TitaniaIntroLength = introClip.length;
        }

        private AudioSource EnsureMusicSource(AudioSource source, string sourceName, AudioSource template)
        {
            if (source == null)
            {
                GameObject sourceObject = new GameObject(sourceName);
                sourceObject.transform.SetParent(transform, false);
                source = sourceObject.AddComponent<AudioSource>();
            }
            source.playOnAwake = false;
            source.spatialBlend = 0f;
            if (template != null)
            {
                source.outputAudioMixerGroup = template.outputAudioMixerGroup;
                source.volume = template.volume;
                source.priority = template.priority;
            }
            return source;
        }

        private static void AddIfPresent(List<AudioSource> sources, AudioSource source)
        {
            if (source != null)
            {
                sources.Add(source);
            }
        }

        private void EndIntro()
        {
            IntroEnded = true;
        }
        private void PlayLoop(float delay, AudioSource loop)
        {
            if (loop != null)
            {
                loop.PlayDelayed(delay);
            }
        }
        private void PlayIntro(AudioSource intro)
        {
            if (intro != null)
            {
                intro.Play();
            }
        }
        public void MuteSource(AudioSource source)
        {
            if (source != null)
            {
                source.mute = true;
            }
        }
        public void Pause()
        {
            if (IntroEnded)
            {
                Loops.ForEach((source) =>
                {
                    source.Pause();
                });
            }
            else
            {
                Loops.ForEach((source) =>
                {
                    source.Stop();
                });
                Intros.ForEach((source) =>
                {
                    source.Pause();
                });
            }
        }
        public void Play()
        {
            if (IntroEnded)
            {
                Loops.ForEach((source) =>
                {
                    source.Play();
                });
            }
            else
            {
                float timeLeft = IntroLength;
                Intros.ForEach((source) =>
                {
                    source.Play();
                    timeLeft = IntroLength - source.time;
                });

                Loops.ForEach((source) =>
                {
                    PlayLoop(timeLeft, source);
                });
            }
        }
        public void UnMuteSource(AudioSource source)
        {
            if (source != null)
            {
                source.mute = false;
            }
        }
    }
}