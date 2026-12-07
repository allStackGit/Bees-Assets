using Assets.Scripts;
using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using Assets.Scripts.Scenes;
using Assets.Scripts.UI_Components;
using Newtonsoft.Json.Linq;
using System;
using System.Collections;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text.RegularExpressions;
using System.Threading;
using System.Xml.Linq;
using Unity.Mathematics;

using UnityEngine;
using UnityEngine.UI;
using WebSocketSharp;
using static UnityEngine.GraphicsBuffer;
using static UnityEngine.RuleTile.TilingRuleOutput;
using Random = System.Random;

namespace Assets.Scripts
{
    
    public static partial class Utilities
    {
        private static Random _rnd = new Random();

        public static IDisposable UseDeterministicRandom(int seed)
        {
            Random previous = _rnd;
            _rnd = new Random(seed);
            return new RandomScope(previous);
        }

        private sealed class RandomScope : IDisposable
        {
            private Random _previous;

            public RandomScope(Random previous)
            {
                _previous = previous;
            }

            public void Dispose()
            {
                if (_previous == null)
                {
                    return;
                }

                _rnd = _previous;
                _previous = null;
            }
        }
        private static long _uniqueHash_tempHash;

        public static long Hash()
        {
            return Unique53Hash();
        }

        public static long UniqueHash()
        {
            _uniqueHash_tempHash = RandomLong(10000000);
            while (ConfigData.UsedHashes.Contains(_uniqueHash_tempHash))
            {
                Debug.LogWarning($"A duplicate hash was found! {_uniqueHash_tempHash} There are {ConfigData.UsedHashes.Count} unique hashes stored");
                _uniqueHash_tempHash = RandomLong(10000000);
            }
            ConfigData.UsedHashes.Add(_uniqueHash_tempHash);
            return _uniqueHash_tempHash;
        }

        private static readonly long _clientId = GenerateClientId();
        private static long _counter = 0;

        private static long GenerateClientId()
        {
            Span<byte> buf = stackalloc byte[4];
            RandomNumberGenerator.Fill(buf);
            int raw = BitConverter.ToInt32(buf);
            return (uint)raw & ((1 << 21) - 1);
        }

        private static uint _ctr;
        private static long _id;
        public static long Unique53Hash()
        {
            _ctr = (uint)Interlocked.Increment(ref _counter);
            _id = (_clientId << 32) | _ctr;
            return _id;
        }

        private static int _shuffle_n;
        private static int _shuffle_k;
        private static object _shuffle_value;

        public static void Shuffle<T>(this List<T> list)
        {
            _shuffle_n = list.Count;
            while (_shuffle_n > 1)
            {
                _shuffle_n--;
                _shuffle_k = _rnd.Next(_shuffle_n + 1);
                _shuffle_value = list[_shuffle_k];
                list[_shuffle_k] = list[_shuffle_n];
                list[_shuffle_n] = (T)_shuffle_value;
            }
        }

        private static ScaledTimer _shakeTimer = new ScaledTimer();
        private static ScaledTimer _cancelTimer = new ScaledTimer();
        public static void ShakeObject(GameObject gameObject, Vector2 originalPosition)
        {
            gameObject.transform.localPosition = originalPosition + new Vector2(RandomFloat(.5f) * RandomSign(), RandomFloat(.5f) * RandomSign());
            gameObject.transform.localEulerAngles = new Vector3(0, 0, RandomFloat(15f) * RandomSign());
        }

        public static void Shake(Level level, GameObject gameObject, float duration, Action endAction)
        {
            Vector2 originalPosition = gameObject.transform.localPosition;
            _shakeTimer.Reuse(.025f, () =>
            {
                ShakeObject(gameObject, originalPosition);
            }, true);
            level.AddTimer(_shakeTimer);
            _cancelTimer.Reuse(duration, () =>
            {
                CancelShake(level);
                endAction();
            }, false);
            level.AddTimer(_cancelTimer);
        }

        public static void CancelShake(Level level)
        {
            level.CancelTimer(_shakeTimer);
        }

        public static bool AreVectorsEqual(Vector2 a, Vector2 b)
        {
            return Math.Floor(a.x) == Math.Floor(b.x) && Math.Floor(a.y) == Math.Floor(b.y);
        }
        public static Random GetRandom()
        {
            return _rnd;
        }
        public static int RandomInt(int max = int.MaxValue) 
        {
            return _rnd.Next(max);
        }
        private static readonly string _letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        public static char RandomLetter()
        {
            return _letters[RandomInt(_letters.Length)];
        }
        private static string hexidecimal = "abcdef0123456789";
        public static string hexidecimalString()
        {
            string str = "";
            for (int i = 0; i < 16; i++)
            {
                str += hexidecimal[RandomInt(hexidecimal.Length)];
            }
            return str;
        }
        public static long RandomLong(int max = int.MaxValue)
        {
            return (long) _rnd.Next(max) * _rnd.Next(max);
        }
        public static float RandomFloat(float max)
        {
            return (float) _rnd.NextDouble() * max;
        }
        public static int RandomSign()
        {
            return RandomInt(2) > 0 ? 1 : -1;
        }
        public static bool CoinToss()
        {
            return RandomInt(2) == 0;
        }
        private static Vector2 _randomCoordinate_newLocation;
        private static int _randomCoordinate_loops;

        public static Vector2 RandomCoordinate(Level level, Vector2 position, Vector2 maxDistance, Vector2 minDistance)
        {
            _randomCoordinate_newLocation = Vector2.zero;
            _randomCoordinate_loops = 0;
            while ((_randomCoordinate_newLocation == Vector2.zero || !VectorInBounds(level, _randomCoordinate_newLocation)) && _randomCoordinate_loops < 35)
            {
                _randomCoordinate_newLocation = new Vector2(
                    position.x + (RandomFloat(maxDistance.x) + minDistance.x) * RandomSign(),
                    position.y + (RandomFloat(maxDistance.y) + minDistance.y) * RandomSign()
                );
                _randomCoordinate_loops++;
            }
            if (_randomCoordinate_loops == 100)
            {
            }
            return _randomCoordinate_newLocation;
        }

        public static bool VectorInBounds(Level level, Vector2 vector)
        {
            return (vector.x > level.MinX && vector.x < level.MaxX && vector.y > level.MinY && vector.y < level.MaxY);
        }

        public static float AngleBetweenPoints(Vector2 a, Vector2 b)
        {
            return Mathf.Atan2(a.x - b.x, a.y - b.y);
        }

        public static Vector2 DirectionBetweenPoints(Vector2 a, Vector2 b)
        {
            return (a - b).normalized;
        }

        public static float AngleBetweenThreePoints(Vector2 a, Vector2 b, Vector2 c)
        {
            return AngleBetweenPoints(c, a) - AngleBetweenPoints(b, a);
        }

        private static string[] _generateName_consonants = { "b", "c", "d", "f", "g", "h", "j", "k", "l", "m", "l", "n", "p", "q", "r", "s", "sh", "zh", "t", "v", "w", "x" };
        private static string[] _generateName_vowels = { "a", "e", "i", "o", "u", "ae", "y" };
        private static string _generateName_result;
        private static string _generateName_firstPiece;
        private static int _generateName_lettersAdded;

        public static string GenerateCommanderName()
        {
            return $"{GenerateName()} {GenerateName()}";
        }

        public static string GenerateName(int length = 0)
        {
            if (length == 0)
            {
                length = RandomInt(5) + 1;
            }
            _generateName_result = "";
            _generateName_firstPiece = _generateName_consonants[_rnd.Next(_generateName_consonants.Length)];
            _generateName_firstPiece = _generateName_firstPiece.Substring(0, 1).ToUpper() + _generateName_firstPiece.Substring(1);
            _generateName_result += _generateName_firstPiece;
            _generateName_result += _generateName_vowels[_rnd.Next(_generateName_vowels.Length)];
            _generateName_lettersAdded = 2;
            while (_generateName_lettersAdded < length)
            {
                _generateName_result += _generateName_consonants[_rnd.Next(_generateName_consonants.Length)];
                _generateName_lettersAdded++;
                _generateName_result += _generateName_vowels[_rnd.Next(_generateName_vowels.Length)];
                _generateName_lettersAdded++;
            }
            foreach (string word in ConfigData.Configuration.CensoredWords)
            {
                if (_generateName_result.Contains(word.ToLower()))
                {
                    return GenerateName(length);
                }
            }
            return _generateName_result;
        }

        private static Vector2 worldUnitsToScreenPixels_baseWorldPoint;
        private static Vector2 worldUnitsToScreenPixels_screenPoint;
        private static Vector2 screenPixelsToWorldUnits_baseWorldPoint;
        private static Vector2 screenPixelsToWorldUnits_worldPoint;
        private static string writeJsonFile_path;
        private static string writeTextFile_path;

        public static Vector2 WorldUnitsToScreenPixels(Vector2 vector, Camera camera)
        {
            worldUnitsToScreenPixels_baseWorldPoint = camera.WorldToScreenPoint(Vector2.zero);
            worldUnitsToScreenPixels_screenPoint = camera.WorldToScreenPoint(vector);
            return new Vector2(Mathf.Abs(worldUnitsToScreenPixels_baseWorldPoint.x - worldUnitsToScreenPixels_screenPoint.x),
                               Mathf.Abs(worldUnitsToScreenPixels_baseWorldPoint.y - worldUnitsToScreenPixels_screenPoint.y));
        }

        public static Vector2 ScreenPixelsToWorldUnits(Vector2 vector, Camera camera)
        {
            screenPixelsToWorldUnits_baseWorldPoint = camera.ScreenToWorldPoint(Vector2.zero);
            screenPixelsToWorldUnits_worldPoint = camera.ScreenToWorldPoint(vector);
            return new Vector2(Mathf.Abs(screenPixelsToWorldUnits_baseWorldPoint.x - screenPixelsToWorldUnits_worldPoint.x),
                               Mathf.Abs(screenPixelsToWorldUnits_baseWorldPoint.y - screenPixelsToWorldUnits_worldPoint.y));
        }

        public static void WriteJsonFile(string contents)
        {
            writeJsonFile_path = $"{ConfigData.GetBasePath()}/{Hash()}.json";
            File.WriteAllText(writeJsonFile_path, contents);
        }

        public static void WriteTextFile(string contents)
        {
            writeTextFile_path = $"{ConfigData.GetBasePath()}/{Hash()}.txt";
            File.WriteAllText(writeTextFile_path, contents);
        }

        private static Texture2D sourceTexture_SetChangablePixelsForImage;
        private static Color[] pixels_SetChangablePixelsForImage;
        private static List<int> indexes_SetChangablePixelsForImage;
        private static float threshhold;
        private static float threshholdSquared;
        private static int c;
        private static int _i;
        private static float colorR;
        private static float colorG;
        private static float colorB;
        private static float deltaR;
        private static float deltaG;
        private static float deltaB;
        private static float distanceSquared;

        public static int[] GetChangablePixelsForImage(Color[] colors, Sprite sprite)
        {
            sourceTexture_SetChangablePixelsForImage = sprite.texture;
            pixels_SetChangablePixelsForImage = sourceTexture_SetChangablePixelsForImage.GetPixels();
            indexes_SetChangablePixelsForImage = new List<int>();
            threshhold = .035f;
            threshholdSquared = threshhold * threshhold;

            for (c = 0; c < colors.Length; c++)
            {
                colorR = colors[c].r;
                colorG = colors[c].g;
                colorB = colors[c].b;
                for (_i = 0; _i < pixels_SetChangablePixelsForImage.Length; _i++)
                {
                    deltaR = pixels_SetChangablePixelsForImage[_i].r - colorR;
                    deltaG = pixels_SetChangablePixelsForImage[_i].g - colorG;
                    deltaB = pixels_SetChangablePixelsForImage[_i].b - colorB;
                    distanceSquared = (deltaR * deltaR) + (deltaG * deltaG) + (deltaB * deltaB);
                    if (distanceSquared < threshholdSquared && pixels_SetChangablePixelsForImage[_i].a > 0)
                    {
                        indexes_SetChangablePixelsForImage.Add(_i);
                    }
                }
            }

            return indexes_SetChangablePixelsForImage.ToArray();
        }

        public static IEnumerator CacheSquadCustomSprites(SavedSquad squad, Dictionary<ConfigData.ShipTypes, List<Sprite>> shipPartSprites, string type, Dictionary<ConfigData.ShipTypes, Vector2Int> sizes, Dialogue dialogue = null)
        {
            float cacheSquadStartTime = Time.realtimeSinceStartup;

            if (squad.HasCustomColor)
            {
                List<SquadShip> cacheSquadShips = squad.GetSquadShips().ToList();
                for (int i = 0; i < cacheSquadShips.Count; i++) 
                {
                    SquadShip cacheSquadShip = cacheSquadShips[i];
                    if (cacheSquadShip.ShipType == ConfigData.ShipTypes.Carrier)
                    {
                        cacheSquadShips.Add(new SquadShip(-1, ConfigData.ShipTypes.Drone, Vector2.zero));
                        cacheSquadShips.Add(new SquadShip(-1, ConfigData.ShipTypes.Striker, Vector2.zero));
                    }

                    if (shipPartSprites.ContainsKey(cacheSquadShip.ShipType))
                    {
                        Color[]  cacheSquadColors = ConfigData.ChangeableShipColors.GetValueOrDefault(cacheSquadShip.ShipType);
                        int cacheSquadIndex = 0;
                        List<Sprite> cacheSquadSprites = shipPartSprites[cacheSquadShip.ShipType];
                        for (int j = 0; j < cacheSquadSprites.Count; j++)
                        {
                            Sprite cacheSquadSprite = cacheSquadSprites[j];
                            if (((cacheSquadShip.ShipType == ConfigData.ShipTypes.Factory || cacheSquadShip.ShipType == ConfigData.ShipTypes.WarpGate) && cacheSquadIndex > 0) || type == "remains")
                            {
                                int[] cacheSquadChangeablePixels = GetChangablePixelsForImage(cacheSquadColors, cacheSquadSprite);
                                yield return ConfigData.WaitForEndOfFrame;
                                Texture2D cacheSquadSourceTexture = cacheSquadSprite.texture;
                                Color[]  cacheSquadPixels = cacheSquadSourceTexture.GetPixels();
                                yield return ConfigData.WaitForEndOfFrame;

                                for (int p = 0; p < cacheSquadChangeablePixels.Length; p++) 
                                {
                                    Color cacheSquadColor = squad.Color;
                                    cacheSquadColor.a = cacheSquadPixels[cacheSquadChangeablePixels[p]].a;
                                    cacheSquadPixels[cacheSquadChangeablePixels[p]] = cacheSquadColor;
                                }

                                Texture2D cacheSquadChangedTexture = new Texture2D(cacheSquadSourceTexture.width, cacheSquadSourceTexture.height);
                                cacheSquadChangedTexture.filterMode = FilterMode.Point;
                                yield return ConfigData.WaitForEndOfFrame;
                                cacheSquadChangedTexture.SetPixels(cacheSquadPixels);

                                Vector2Int cacheSquadSpriteSize = sizes[cacheSquadShip.ShipType];
                                int cacheSquadSpriteRows = cacheSquadSourceTexture.height / cacheSquadSpriteSize.y;
                                int cacheSquadSpriteColumns = cacheSquadSourceTexture.width / cacheSquadSpriteSize.x;

                                for (int y = 0; y < cacheSquadSpriteRows; y++)
                                {
                                    for (int x = 0; x < cacheSquadSpriteColumns; x++)
                                    {
                                        Sprite cacheSquadRecoloredSprite = Sprite.Create(cacheSquadChangedTexture, new Rect(cacheSquadSpriteSize.x * x, (cacheSquadSourceTexture.height - cacheSquadSpriteSize.y * y) - cacheSquadSpriteSize.y, cacheSquadSpriteSize.x, cacheSquadSpriteSize.y), ConfigData.HalfSize);
                                        yield return ConfigData.WaitForEndOfFrame;

                                        try
                                        {
                                            cacheSquadShip.GetFleetShip().SaveSpriteToCache(cacheSquadIndex, type, cacheSquadRecoloredSprite.texture.GetPixels(cacheSquadSpriteSize.x * x, (cacheSquadSourceTexture.height - cacheSquadSpriteSize.y * y) - cacheSquadSpriteSize.y, cacheSquadSpriteSize.x, cacheSquadSpriteSize.y), cacheSquadSpriteSize, squad.Color);
                                        }
                                        catch (Exception e)
                                        {
                                        }
                                        cacheSquadIndex++;
                                        yield return ConfigData.WaitForEndOfFrame;
                                    }
                                }
                            }
                            else
                            {
                                Vector2Int cacheSquadSpriteSize = sizes[cacheSquadShip.ShipType];
                                if (j > 0)
                                {
                                    cacheSquadSpriteSize = new Vector2Int(cacheSquadSprite.texture.width, cacheSquadSprite.texture.height);
                                }

                                int[] cacheSquadChangeablePixels = GetChangablePixelsForImage(cacheSquadColors, cacheSquadSprite);
                                yield return ConfigData.WaitForEndOfFrame;
                                Sprite cacheSquadRecoloredSprite = SetImageColor(squad.Color, cacheSquadSprite, cacheSquadChangeablePixels);
                                yield return ConfigData.WaitForEndOfFrame;

                                try
                                {
                                    cacheSquadShip.GetFleetShip().SaveSpriteToCache(cacheSquadIndex, "ship", cacheSquadRecoloredSprite.texture.GetPixels(), cacheSquadSpriteSize, squad.Color);
                                }
                                catch (Exception e)
                                {
                                }
                                cacheSquadIndex++;
                                yield return ConfigData.WaitForEndOfFrame;
                            }
                            yield return ConfigData.WaitForEndOfFrame;
                        }

                        yield return ConfigData.WaitForEndOfFrame;
                    }
                }
                yield return ConfigData.WaitForEndOfFrame;
                ConfigData.CurrentShips.SaveFleetData();
            }


            if (dialogue != null)
            {
                dialogue.Hide();
            }
        }

        private static Texture2D _setImageSourceTexture;
        private static Color[] _setImagePixels;
        private static Texture2D _setImageChangedTexture;
        private static Sprite _setImageRecoloredSprite;
        private static int _setImagePixelIndex;
        private static Vector2 _setImageHalf = Vector2.one / 2;

        public static Sprite SetImageColor(Color color, Sprite sprite, int[] changeablePixels)
        {
            _setImageSourceTexture = sprite.texture;
            _setImagePixels = _setImageSourceTexture.GetPixels();

            for (_setImagePixelIndex = 0; _setImagePixelIndex < changeablePixels.Length; _setImagePixelIndex++)
            {
                _setImagePixels[changeablePixels[_setImagePixelIndex]] = color;
            }
            _setImageChangedTexture = new Texture2D(_setImageSourceTexture.width, _setImageSourceTexture.height);
            _setImageChangedTexture.filterMode = FilterMode.Point;

            _setImageChangedTexture.SetPixels(_setImagePixels);
            _setImageChangedTexture.Apply(true);
            _setImageRecoloredSprite = Sprite.Create(_setImageChangedTexture, new Rect(0, 0, _setImageSourceTexture.width, _setImageSourceTexture.height), _setImageHalf, ConfigData.PixelsPerUnit);
            return _setImageRecoloredSprite;
        }

        private static List<SavedSquad> savedSquads = new List<SavedSquad>();
        private static Color color;
        private static SquadStatBlock Stats;
        private static SavedSquad savedSquad;
        private static List<dynamic> ships;
        private static SquadShip squadShip;

        public static List<SavedSquad> LoadSquadsFromJson(List<dynamic> jsonSquads)
        {
            savedSquads.Clear();
            jsonSquads.ForEach((squad) =>
            {
                color = new Color((float)squad.Color.r, (float)squad.Color.g, (float)squad.Color.b, (float)squad.Color.a);
                Stats = new SquadStatBlock((string)squad.Stats.Commander, (int)squad.Stats.BattlesFought, (int)squad.Stats.BattlesWon,
                    (int)squad.Stats.ShipsLost, (int)squad.Stats.DamageDone, (int)squad.Stats.DamageReceived, (int)squad.Stats.Kills);
                savedSquad = new SavedSquad((long)squad.Id, (int)squad.Side, (string)squad.Name, new Vector2((float)squad.StartingPosition.x, (float)squad.StartingPosition.y),
                    (bool)squad.CeaseFire, (bool)squad.IsMatchingSpeed, ConvertShootingStrategyNameToType[(string)squad.ChosenShootingStrategy], color, Stats);
                ships = squad.Ships.ToObject<List<dynamic>>();
                ships.ForEach((ship) =>
                {
                    squadShip = new SquadShip((long)ship.FleetId, ConvertShipNameToShipType[(string)ship.ShipType], new Vector2((float)ship.Offset.x, (float)ship.Offset.y));
                    savedSquad.AddShipToSquad(squadShip);
                });
                savedSquads.Add(savedSquad);
            });
            return savedSquads.ToList();
        }

        private static List<(Vector2, Vector2)> _obstacles = new List<(Vector2, Vector2)>();
        private static (Vector2, Vector2) _obstacle;
        public static List<(Vector2, Vector2)> LoadObstaclesFromJson(List<dynamic> jsonObstacles)
        {
            _obstacles.Clear();
            jsonObstacles.ForEach((obstacle) =>
            {
                _obstacle = (new Vector2((float) obstacle.Position.x, (float) obstacle.Position.y), new Vector2((float)obstacle.Scale.x, (float)obstacle.Scale.y));
                _obstacles.Add(_obstacle);
            });
            return _obstacles.ToList();
        }

        private static List<KeyCode> _getAllKeysPressed;

        public static List<KeyCode> GetAllKeys()
        {
            _getAllKeysPressed = new List<KeyCode>();
            if (Input.anyKey)
            {
                foreach (KeyCode _getAllKey in Enum.GetValues(typeof(KeyCode)))
                {
                    if (_getAllKey < KeyCode.Mouse0 && Input.GetKey(_getAllKey))
                    {
                        _getAllKeysPressed.Add(_getAllKey);
                    }
                }
            }
            return _getAllKeysPressed;
        }

        public static Vector2 ForceBounds(float x, float y, float MaxX, float MaxY, float MinX, float MinY)
        {
            return new Vector2(Mathf.Clamp(x, MinX, MaxX), Mathf.Clamp(y, MinY, MaxY));
        }

        private static float _rotatePointCosAngle;
        private static float _rotatePointSinAngle;
        private static Vector2 _rotatePointTranslatedVector;
        private static float _rotatePointRotatedX;
        private static float _rotatePointRotatedY;
        private static Vector2 _rotatePointRotatedVector;

        public static Vector2 RotatePointAroundPoint(Vector2 pivot, Vector2 rotatedPoint, float radians)
        {
            _rotatePointCosAngle = Mathf.Cos(radians);
            _rotatePointSinAngle = Mathf.Sin(radians);
            _rotatePointTranslatedVector = rotatedPoint - pivot;
            _rotatePointRotatedX = _rotatePointTranslatedVector.x * _rotatePointCosAngle - _rotatePointTranslatedVector.y * _rotatePointSinAngle;
            _rotatePointRotatedY = _rotatePointTranslatedVector.x * _rotatePointSinAngle + _rotatePointTranslatedVector.y * _rotatePointCosAngle;
            _rotatePointRotatedVector = new Vector2(_rotatePointRotatedX, _rotatePointRotatedY) + pivot;
            return _rotatePointRotatedVector;
        }

        public static Vector2 CirclePoint(float angle, float distance, Vector2 position)
        {
            angle *= -1;
            angle -= Mathf.PI * .5f;
            return new Vector2((position.x + (Mathf.Cos(angle) * distance)), (position.y + (Mathf.Sin(angle) * distance)));
        }

        private static double _rotateIntPointCosAngle;
        private static double _rotateIntPointSinAngle;
        private static Vector2Int _rotateIntPointTranslatedVector;
        private static double _rotateIntPointRotatedX;
        private static double _rotateIntPointRotatedY;
        private static Vector2Int _rotateIntPointRotatedVector;

        public static Vector2Int RotateIntPointAroundPoint(Vector2Int pivot, Vector2Int rotatedPoint, float radians)
        {
            _rotateIntPointCosAngle = Mathf.Cos(radians);
            _rotateIntPointSinAngle = Mathf.Sin(radians);
            _rotateIntPointTranslatedVector = rotatedPoint - pivot;
            _rotateIntPointRotatedX = _rotateIntPointTranslatedVector.x * _rotateIntPointCosAngle - _rotateIntPointTranslatedVector.y * _rotateIntPointSinAngle;
            _rotateIntPointRotatedY = _rotateIntPointTranslatedVector.x * _rotateIntPointSinAngle + _rotateIntPointTranslatedVector.y * _rotateIntPointCosAngle;
            _rotateIntPointRotatedVector = new Vector2Int(Convert.ToInt32(_rotateIntPointRotatedX), Convert.ToInt32(_rotateIntPointRotatedY)) + pivot;
            return _rotateIntPointRotatedVector;
        }

        public static bool TimedRotation(Turret turret, float rotation, float rotationSpeed)
        {
            return TimedRotationDifference(turret, rotation, rotationSpeed) == 0;
        }

        private static float _timedRotationDifferenceDifference;
        private static float _rotationRate;
        private static Vector3 _forward = Vector3.forward;
        private const int _levelOfPrecision = 3;
        private const int _levelOfPrecisionNegative = -_levelOfPrecision;

        public static float TimedRotationDifference(Ship ship, float rotation, float rotationSpeed)
        {
            _timedRotationDifferenceDifference = Mathf.DeltaAngle(ship.Rotation, rotation);
            _rotationRate = ship.Stage.FixedDeltaTime * rotationSpeed;

            if (_timedRotationDifferenceDifference > _levelOfPrecision)
            {
                ship.Transform.Rotate(_forward * _rotationRate);
                ship.Rotation += _rotationRate;
                ship.Turrets.ForEach((t) => t.Rotation += _rotationRate);
                return _timedRotationDifferenceDifference;
            }
            else if (_timedRotationDifferenceDifference < _levelOfPrecisionNegative)
            {
                ship.Transform.Rotate(_forward * -_rotationRate);
                ship.Rotation -= _rotationRate;
                ship.Turrets.ForEach((t) => t.Rotation -= _rotationRate);
                return _timedRotationDifferenceDifference;
            }
            return 0;
        }
        public static float TimedRotationDifference(Turret turret, float rotation, float rotationSpeed)
        {
            _timedRotationDifferenceDifference = Mathf.DeltaAngle(turret.Rotation, rotation);
            _rotationRate = turret.Stage.FixedDeltaTime * rotationSpeed;

            if (_timedRotationDifferenceDifference > _levelOfPrecision)
            {
                turret.PieceTransform.Rotate(_forward * _rotationRate);
                turret.Rotation += _rotationRate;
                return _timedRotationDifferenceDifference;
            }
            else if (_timedRotationDifferenceDifference < _levelOfPrecisionNegative)
            {
                turret.PieceTransform.Rotate(_forward * -_rotationRate);
                turret.Rotation -= _rotationRate;
                return _timedRotationDifferenceDifference;
            }
            else if (_timedRotationDifferenceDifference != 0)
            {
                turret.PieceTransform.eulerAngles = _forward * rotation;
                turret.Rotation = rotation;
            }
            return 0;
        }

        private static float _isRotatedTowardsDifference;

        public static bool IsRotatedTowards(Turret turret, float rotation)
        {
            _isRotatedTowardsDifference = Mathf.DeltaAngle(turret.Rotation, rotation);
            if (_isRotatedTowardsDifference > _levelOfPrecision || _isRotatedTowardsDifference < _levelOfPrecisionNegative)
            {
                return false;
            }
            return true;
        }
        public static bool IsRotatedTowards(Entity entity, float rotation)
        {
            _isRotatedTowardsDifference = Mathf.DeltaAngle(entity.Rotation, rotation);
            if (_isRotatedTowardsDifference > _levelOfPrecision || _isRotatedTowardsDifference < _levelOfPrecisionNegative)
            {
                return false;
            }
            return true;
        }

        private static float _isAimedAtDifference;
        private static float _isAimedAtCloseEnough = 3;

        public static bool IsAimedAt(Turret turret, float rotation)
        {
            _isAimedAtDifference = Mathf.DeltaAngle(turret.Rotation, rotation);
            if (_isAimedAtDifference > _isAimedAtCloseEnough)
            {
                return false;
            }
            else if (_isAimedAtDifference < (0 - _isAimedAtCloseEnough))
            {
                return false;
            }
            else
            {
                return true;
            }
        }

        private static string _listToStringResult;

        public static string ListToString<T>(List<T> list)
        {
            _listToStringResult = "";
            list.ForEach(_listToStringItem => _listToStringResult += $"{_listToStringItem}, ");

            if (_listToStringResult.Length > 2)
            {
                _listToStringResult = _listToStringResult.Remove(_listToStringResult.Length - 2);
            }
            return _listToStringResult;
        }

        private static Image _setUIColorImage;
        private static SpriteRenderer _setUIColorSprite;

        public static void SetUIColor(GameObject gameObject, Color color)
        {
            _setUIColorImage = gameObject.GetComponent<Image>();
            if (_setUIColorImage != null)
            {
                _setUIColorImage.color = color;
            }
            else
            {
                _setUIColorSprite = gameObject.GetComponent<SpriteRenderer>();
                if (_setUIColorSprite != null)
                {
                    _setUIColorSprite.color = color;
                }
                else
                {
                    Debug.LogWarning($"Tried to set the color of {gameObject.name} which doesn't have a UI image.");
                }
            }
        }

        public static void SetBadColor(GameObject gameObject)
        {
            SetUIColor(gameObject, ConfigData.GetUIColor("bad"));
        }
        public static void SetGoodColor(GameObject gameObject)
        {
            SetUIColor(gameObject, ConfigData.GetUIColor("good"));
        }
        public static string ValidateInputString(string str)
        {
            return Regex.Replace(str, @"[^a-zA-Z0-9\-\s!@#%&*_+=:'.?]", "");
        }

        public static List<T> JArrayToList<T>(dynamic jArray)
        {
           return ((JArray)jArray).ToList<dynamic>().ConvertAll((item) => (T)item);
        }

        private static List<string> _jArrayToWeaponTypesWeaponList;

        public static List<ConfigData.WeaponTypes> JArrayToWeaponTypes(dynamic jArray)
        {
            _jArrayToWeaponTypesWeaponList = JArrayToList<string>(jArray);
            return _jArrayToWeaponTypesWeaponList.ConvertAll((_jArrayToWeaponTypesItem) => ConvertWeaponNameToType[_jArrayToWeaponTypesItem]);
        }

        private static List<string> _jArrayToWeaponSoundTypesWeaponList;
        public static List<ConfigData.WeaponSoundTypes> JArrayToWeaponSoundTypes(dynamic jArray)
        {
            _jArrayToWeaponSoundTypesWeaponList = JArrayToList<string>(jArray);
            return _jArrayToWeaponSoundTypesWeaponList.ConvertAll((_jArrayToWeaponTypesItem) => ConvertWeaponSoundNameToType[_jArrayToWeaponTypesItem]);
        }

        private static List<string> _jArrayToProjectileTypesProjectileList;

        public static List<ConfigData.ProjectileTypes> JArrayToProjectileTypes(dynamic jArray)
        {
            _jArrayToProjectileTypesProjectileList = JArrayToList<string>(jArray);
            return _jArrayToProjectileTypesProjectileList.ConvertAll((_jArrayToProjectileTypesItem) => ConvertProjectileNameToType[_jArrayToProjectileTypesItem]);
        }

        private static List<string> _jArrayToShipTypesShipList;

        public static List<ConfigData.ShipTypes> JArrayToShipTypes(dynamic jArray)
        {
            _jArrayToShipTypesShipList = JArrayToList<string>(jArray);
            return _jArrayToShipTypesShipList.ConvertAll((_jArrayToShipTypesItem) => ConvertShipNameToShipType[_jArrayToShipTypesItem]);
        }

        public static Dictionary<K, V> JArrayToDictionary<K, V>(dynamic jArray)
        {
            Dictionary<K, V> dictionary = new Dictionary<K, V>();
            List<dynamic> list = JArrayToList<dynamic>(jArray);
            list.ForEach((item) =>
            {
                Dictionary<K, V> d = ((JObject)item).ToObject<Dictionary<K, V>>();
                dictionary.Add(d.Keys.First(), d.Values.First());
            });
            return dictionary;
        }
        private static Dictionary<ConfigData.ShipTypes, int> _jArrayToShipTypeDictionaryDictionary;
        private static List<dynamic> _jArrayToShipTypeDictionaryList;
        private static Dictionary<string, int> _jArrayToShipTypeDictionaryD;

        public static Dictionary<ConfigData.ShipTypes, int> JArrayToShipTypeDictionary(dynamic jArray)
        {
            _jArrayToShipTypeDictionaryDictionary = new Dictionary<ConfigData.ShipTypes, int>();
            _jArrayToShipTypeDictionaryList = JArrayToList<dynamic>(jArray);
            _jArrayToShipTypeDictionaryList.ForEach((_jArrayToShipTypeDictionaryItem) =>
            {
                _jArrayToShipTypeDictionaryD = ((JObject)_jArrayToShipTypeDictionaryItem).ToObject<Dictionary<string, int>>();
                _jArrayToShipTypeDictionaryDictionary.Add(ConvertShipNameToShipType[_jArrayToShipTypeDictionaryD.Keys.First()], _jArrayToShipTypeDictionaryD.Values.First());
            });
            return _jArrayToShipTypeDictionaryDictionary;
        }

        public static int CalculateTsv(Ship ship)
        {
            return (int) (GetMaxTsv(ship.ShipType) * CalculateHealthFactor(ship)) + (ship.Health > 0 ? ship.FleetShip.MineralsMinedThisLevel : 0);
        }
        public static float CalculateHealthFactor(Ship ship)
        {
            return ship.Health > 0 ? (float)(ship.MaxHealth + ship.Health) / (ship.MaxHealth * 2) : 0;
        }
       
        public static int GetMaxTsv(ConfigData.ShipTypes type)
        {
            return ConfigData.GetShipInfo(type).Tsv;
        }

        public static float CalculateFirepower(int power, int range, float rateOfFire, float rotationRate, float ProjectileValue, float specialFirepower)
        {
            return rateOfFire > 0 ? ((((power*ProjectileValue) / rateOfFire) * Mathf.Clamp(rotationRate/128, .5f, 1.25f)) * Mathf.Pow((range / 20), 2)) : specialFirepower;
        }

        public static bool HasObstaclesInTheWay(Vector2 start, Vector2 end)
        {
            return Physics2D.Linecast(start, end, ConfigData.ObstaclesLayerMask).collider != null;
        }
        public static Collider2D GetObstaclesInTheWay(Vector2 start, Vector2 end)
        {
            return Physics2D.Linecast(start, end, ConfigData.ObstaclesLayerMask).collider;
        }

        public static void Print2DArray(bool[][] array)
        {
            string line = "";
            for (int x = 0; x < array.Length; x++)
            {
                for (int y = 0; y < array[x].Length; y++)
                {
                    line += $"{(array[y][x] ? "▢" : "■")}";
                }
                line += "\n";
            }
            WriteTextFile(line);
        }

        public static void Print2DArrayAsImage(int[][] array)
        {
            Texture2D texture = new Texture2D(array.Length, array[0].Length, TextureFormat.RGB24, false);
            for (int y = 0; y < array[0].Length; y++)
            {
                for (int x = 0; x < array.Length; x++)
                {
                    if (array[x][y] > 0)
                    {
                        texture.SetPixel(x, array[0].Length-(y+1), new Color(0, ((float)array[x][y] / (array.Length / 2)) + .25f, .25f));
                    } 
                    else
                    {
                        texture.SetPixel(x, array[0].Length - (y + 1), ConfigData.GetUIColor("bad"));
                    }
                }
            }
            string path = $"{ConfigData.GetBasePath()}/{Hash()}.png";
            File.WriteAllBytes(path, texture.EncodeToPNG());
        }

        public static long GetNegativeFleetshipId()
        {
            return -(Hash() + ConfigData.CurrentShips.GetFleetShips().Count);
        }
        public static long GetNegativeSavedSquadId()
        {
            return -(Hash() + ConfigData.CurrentShips.GetSavedSquads().Count);
        }
    }
}
