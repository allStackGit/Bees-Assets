using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using System;
using System.Collections.Generic;
using System.Linq;
using UnityEngine;

namespace Assets.Scripts.Levels
{
    public partial class Pathfinder
    {
        private const int StaticDynamicLayerFrame = -2;

        public void InitializeMap()
        {
            float start = Time.realtimeSinceStartup;

            // Owned training maps vary every episode. Do not retain a
            // mutable object grid for every historical map dimension.
            // The policy only needs the flat clearance layer until it
            // actually requests a conventional A* route.
            bool ownedHeadless = Level.HasOwnedSimulationClock && !Level.Stage.IsRendering;
            bool deferSearch = ownedHeadless && !HasActivePathWorkers();
            if (deferSearch)
            {
                _grid = null;
                currentNode = null;
                Array.Clear(GridNodes, 0, GridNodes.Length);
                Array.Clear(StartNodes, 0, StartNodes.Length);
                Array.Clear(EndNodes, 0, EndNodes.Length);
                Array.Clear(_openHeaps, 0, _openHeaps.Length);
            }
            else if (ownedHeadless)
            {
                _grid = new Grid(Width, Height, this);
            }
            else if (!Level.Stage.PathfinderGrids.ContainsKey((Width, Height)))
            {
                _grid = new Grid(Width, Height, this);
                Level.Stage.PathfinderGrids.Add((Width, Height), _grid);
            }
            else
            {
                _grid = Level.Stage.PathfinderGrids.GetValueOrDefault((Width, Height));
                _grid.Pathfinder = this;
                _grid.Reset();
            }

            _totalNodes = Width * Height;
            _baseClearance = new int[_totalNodes];
            if (deferSearch)
                Array.Fill(_baseClearance, 1);
            _staticConnectivityByClearance.Clear();

            GameObject[] obstacles = PathfinderObstacleScope.GetActiveObstacleObjects(Level);

            for (int i = 0; i < ConfigData.MaxThreads; i++)
            {
                ObstaclePoints[i] = new List<int[][]>();
            }

            for (int i = 0; i < obstacles.Length; i++)
            {
                GameObject obstacleObject = obstacles[i];
                Obstacle obstacle = obstacleObject.GetComponent<Obstacle>();
                if (obstacle == null)
                {
                    continue;
                }

                try
                {
                    obstacle.Setup(Level);
                }
                catch (Exception)
                {
                    Debug.LogError(
                        $"Pathfinder failed to set up obstacle '{obstacleObject.name}' ({obstacle.GetType().Name}). " +
                        $"Level assigned: {obstacle.Level != null}; Stage assigned: {obstacle.Stage != null}; " +
                        $"Collider assigned: {obstacle.Collider != null}; Clearance collider assigned: {obstacle.ClearanceMappingCollider != null}.");
                    // Preserve the original exception stack. `throw e` reset the stack to this catch
                    // block, which made the Pluto III failure appear to originate here instead of
                    // revealing the actual dereference inside Obstacle.Setup.
                    throw;
                }

                obstacle.MapPointsIndex = AddObstacle(obstacle);
                ObstaclePoints[0][obstacle.MapPointsIndex] = ShouldBakeStaticObstacle(obstacle)
                    ? GetObstaclePoints(obstacle, 0, 0)
                    : new int[][] { };

                foreach (int[] point in ObstaclePoints[0][obstacle.MapPointsIndex])
                {
                    if (point[0] >= 0 && point[0] < Width && point[1] >= 0 && point[1] < Height)
                    {
                        if (deferSearch)
                            _baseClearance[ToIndex(point[0], point[1])] = 0;
                        else
                        {
                            _grid.Nodes[point[0]][point[1]].Clearance = 0;
                            _grid.Nodes[point[0]][point[1]].OriginalClearance = 0;
                        }
                    }
                    else if (obstacle.ObstacleType != ConfigData.ObstacleTypes.MapBorder)
                    {
                    }
                }
            }

            if (deferSearch)
                CalculateClearance(_baseClearance, int.MaxValue);
            else
                CalculateClearance(_grid.Nodes, 0, Width, 0, Height, int.MaxValue, false);
            _dynamicClearance = new int[_totalNodes];
            _threadClearance = new int[ConfigData.MaxThreads][];
            _costToHere = new int[ConfigData.MaxThreads][];
            _totalCost = new int[ConfigData.MaxThreads][];
            _heuristicCost = new int[ConfigData.MaxThreads][];
            _previousIndex = new int[ConfigData.MaxThreads][];
            _openStamp = new int[ConfigData.MaxThreads][];
            _closedStamp = new int[ConfigData.MaxThreads][];
            _searchStamp = new int[ConfigData.MaxThreads];

            if (!deferSearch)
                for (int y = 0; y < Height; y++)
                    for (int x = 0; x < Width; x++)
                        _baseClearance[ToIndex(x, y)] = _grid.Nodes[x][y].Clearance;
            _staticSignedClearance = BuildStaticSignedClearance(_baseClearance);
            Array.Copy(_baseClearance, _dynamicClearance, _totalNodes);
            _dynamicLayerFrame = StaticDynamicLayerFrame;

            for (int i = 0; i < ConfigData.MaxThreads; i++)
            {
                ObstaclePoints[i] = ObstaclePoints[0].ToList();
                if (!deferSearch)
                    EnsureSearchWorkspace(i);
            }

            float end = (Time.realtimeSinceStartup - start) * 1000;
        }

        private void EnsureSearchWorkspace(int i)
        {
            if (_threadClearance[i] != null)
                return;

            if (_grid == null)
            {
                // Compatibility nodes are needed by the conventional
                // path request/debug API, not by clearance observations.
                _grid = new Grid(Width, Height, this);
                SyncNodeClearanceFromBase();
            }

            _threadClearance[i] = new int[_totalNodes];
            _costToHere[i] = new int[_totalNodes];
            _totalCost[i] = new int[_totalNodes];
            _heuristicCost[i] = new int[_totalNodes];
            _previousIndex[i] = new int[_totalNodes];
            _openStamp[i] = new int[_totalNodes];
            _closedStamp[i] = new int[_totalNodes];
            Array.Copy(_baseClearance, _threadClearance[i], _totalNodes);

            int nodeCount = 0;
            GridNodes[i] = new MapNode[Width][];
            for (int x = 0; x < Width; x++)
            {
                GridNodes[i][x] = new MapNode[Height];
                for (int y = 0; y < Height; y++)
                {
                    int clearance = _baseClearance[ToIndex(x, y)];
                    MapNode node = new MapNode(x, y, _grid, nodeCount++);
                    node.Clearance = clearance;
                    node.OriginalClearance = clearance;
                    node.CostToHere = int.MaxValue;
                    node.TotalCost = int.MaxValue;
                    node.PreviousNode = MapNode.NullNode;
                    GridNodes[i][x][y] = node;
                }
            }
        }

        public int AddObstacle(Obstacle obstacle)
        {
            for (int i = 0; i < ConfigData.MaxThreads; i++)
            {
                ObstaclePoints[i].Add(new int[][] { });
            }

            if (obstacle.ObstacleType == ConfigData.ObstacleTypes.CollisionAsteroid && !HasMovingObstacles)
            {
                HasMovingObstacles = true;
            }
            return ObstaclePoints[0].Count - 1;
        }

        public int[][] GetObstaclePoints(Obstacle obstacle, float xVelocity, float yVelocity)
        {
            Collider2D collider = obstacle.ClearanceMappingCollider != null
                ? obstacle.ClearanceMappingCollider
                : obstacle.Collider;

            Bounds bounds = collider.bounds;
            float speedPaddingX = Mathf.Abs(xVelocity) * 2.5f;
            float speedPaddingY = Mathf.Abs(yVelocity) * 2.5f;
            bounds.Expand(new Vector3(speedPaddingX * 2f, speedPaddingY * 2f, 0));

            Vector2Int min = ConvertToMapCoordinates(
                PathfinderObstacleScope.WorldToLevel(Level, new Vector2(bounds.min.x, bounds.max.y)));
            Vector2Int max = ConvertToMapCoordinates(
                PathfinderObstacleScope.WorldToLevel(Level, new Vector2(bounds.max.x, bounds.min.y)));
            int startX = Mathf.Clamp(Mathf.Min(min.x, max.x), 0, Width - 1);
            int endX = Mathf.Clamp(Mathf.Max(min.x, max.x), 0, Width - 1);
            int startY = Mathf.Clamp(Mathf.Min(min.y, max.y), 0, Height - 1);
            int endY = Mathf.Clamp(Mathf.Max(min.y, max.y), 0, Height - 1);

            HashSet<int> pointSet = new HashSet<int>();
            List<int[]> points = new List<int[]>();

            for (int x = startX; x <= endX; x++)
            {
                for (int y = startY; y <= endY; y++)
                {
                    if (DoesColliderTouchNode(collider, x, y, xVelocity, yVelocity))
                    {
                        int key = (y * Width) + x;
                        if (pointSet.Add(key))
                        {
                            points.Add(new int[] { x, y });
                        }
                    }
                }
            }

            return points.ToArray();
        }

        private bool DoesColliderTouchNode(Collider2D collider, int x, int y, float xVelocity, float yVelocity)
        {
            Vector2 center = ConvertToLevelCoordinates(x, y);
            float halfCell = Scale * 0.5f;
            Vector2 worldCenter = PathfinderObstacleScope.LevelToWorld(Level, center);
            Vector2 worldBottomLeft = PathfinderObstacleScope.LevelToWorld(Level, new Vector2(center.x - halfCell, center.y - halfCell));
            Vector2 worldTopLeft = PathfinderObstacleScope.LevelToWorld(Level, new Vector2(center.x - halfCell, center.y + halfCell));
            Vector2 worldBottomRight = PathfinderObstacleScope.LevelToWorld(Level, new Vector2(center.x + halfCell, center.y - halfCell));
            Vector2 worldTopRight = PathfinderObstacleScope.LevelToWorld(Level, new Vector2(center.x + halfCell, center.y + halfCell));

            if (collider.OverlapPoint(worldCenter) ||
                collider.OverlapPoint(worldBottomLeft) ||
                collider.OverlapPoint(worldTopLeft) ||
                collider.OverlapPoint(worldBottomRight) ||
                collider.OverlapPoint(worldTopRight))
            {
                return true;
            }

            Vector2 closestLocal = PathfinderObstacleScope.WorldToLevel(Level, collider.ClosestPoint(worldCenter));
            if (Mathf.Abs(closestLocal.x - center.x) <= halfCell && Mathf.Abs(closestLocal.y - center.y) <= halfCell)
            {
                return true;
            }

            if (xVelocity != 0 || yVelocity != 0)
            {
                Vector2 projectedCenter = center - new Vector2(xVelocity, yVelocity) * 2.5f;
                Vector2 projectedWorldCenter = PathfinderObstacleScope.LevelToWorld(Level, projectedCenter);
                closestLocal = PathfinderObstacleScope.WorldToLevel(Level, collider.ClosestPoint(projectedWorldCenter));
                return Mathf.Abs(closestLocal.x - projectedCenter.x) <= halfCell &&
                       Mathf.Abs(closestLocal.y - projectedCenter.y) <= halfCell;
            }

            return false;
        }

        private void FillObstaclePointIndexes(Obstacle obstacle, float xVelocity, float yVelocity, List<int> points, HashSet<int> pointSet)
        {
            points.Clear();
            pointSet.Clear();

            Collider2D collider = obstacle.ClearanceMappingCollider != null
                ? obstacle.ClearanceMappingCollider
                : obstacle.Collider;
            Bounds bounds = collider.bounds;
            float speedPaddingX = Mathf.Abs(xVelocity) * 2.5f;
            float speedPaddingY = Mathf.Abs(yVelocity) * 2.5f;
            bounds.Expand(new Vector3(speedPaddingX * 2f, speedPaddingY * 2f, 0));

            Vector2Int min = ConvertToMapCoordinates(
                PathfinderObstacleScope.WorldToLevel(Level, new Vector2(bounds.min.x, bounds.max.y)));
            Vector2Int max = ConvertToMapCoordinates(
                PathfinderObstacleScope.WorldToLevel(Level, new Vector2(bounds.max.x, bounds.min.y)));
            int startX = Mathf.Clamp(Mathf.Min(min.x, max.x), 0, Width - 1);
            int endX = Mathf.Clamp(Mathf.Max(min.x, max.x), 0, Width - 1);
            int startY = Mathf.Clamp(Mathf.Min(min.y, max.y), 0, Height - 1);
            int endY = Mathf.Clamp(Mathf.Max(min.y, max.y), 0, Height - 1);

            for (int x = startX; x <= endX; x++)
            {
                for (int y = startY; y <= endY; y++)
                {
                    if (DoesColliderTouchNode(collider, x, y, xVelocity, yVelocity))
                    {
                        int index = ToIndex(x, y);
                        if (pointSet.Add(index))
                        {
                            points.Add(index);
                        }
                    }
                }
            }
        }

        public void UpdateMap(int threadIndex, Ship ship)
        {
            UpdateDynamicObstacleLayer();
            EnsureSearchWorkspace(threadIndex);
            Array.Copy(_dynamicClearance, _threadClearance[threadIndex], _totalNodes);
        }

        private void UpdateDynamicObstacleLayer()
        {
            if (_staticObstacleLayerDirty)
            {
                RebuildStaticObstacleLayer();
            }

            if (!Level.ActivateCollisionAsteroids)
            {
                if (_dynamicLayerFrame != StaticDynamicLayerFrame)
                {
                    Array.Copy(_baseClearance, _dynamicClearance, _totalNodes);
                    _dynamicLayerFrame = StaticDynamicLayerFrame;
                }
                return;
            }

            int frame = Level.SimulationFixedUpdates;
            if (_dynamicLayerFrame == frame)
            {
                return;
            }

            Array.Copy(_baseClearance, _dynamicClearance, _totalNodes);

            for (int i = 0; i < Level.State.Obstacles.Count; i++)
            {
                Obstacle obstacle = Level.State.Obstacles[i];
                if (ShouldAvoidDynamicObstacle(obstacle))
                {
                    Vector2 velocity = Vector2.zero;
                    if (obstacle is CollisionAsteroid asteroid)
                    {
                        velocity = asteroid.Body.linearVelocity;
                    }

                    FillObstaclePointIndexes(obstacle, velocity.x, velocity.y, _obstaclePointIndexes, _obstaclePointIndexSet);
                    for (int pointIndex = 0; pointIndex < _obstaclePointIndexes.Count; pointIndex++)
                    {
                        _dynamicClearance[_obstaclePointIndexes[pointIndex]] = 0;
                    }
                }
            }

            CalculateClearance(_dynamicClearance, int.MaxValue);
            _dynamicLayerFrame = frame;
        }

        private bool ShouldBakeStaticObstacle(Obstacle obstacle)
        {
            if (obstacle == null ||
                obstacle.IsDead ||
                !obstacle.gameObject.activeInHierarchy ||
                obstacle.ObstacleType != ConfigData.ObstacleTypes.StaticObstacle)
            {
                return false;
            }

            Collider2D collider = obstacle.ClearanceMappingCollider != null
                ? obstacle.ClearanceMappingCollider
                : obstacle.Collider;
            return collider != null && collider.enabled;
        }

        private bool ShouldAvoidDynamicObstacle(Obstacle obstacle)
        {
            return obstacle != null &&
                !obstacle.IsDead &&
                obstacle.gameObject.activeInHierarchy &&
                obstacle.ObstacleType == ConfigData.ObstacleTypes.CollisionAsteroid;
        }

        private void RebuildStaticObstacleLayer()
        {
            if (_baseClearance == null)
            {
                return;
            }

            for (int i = 0; i < _totalNodes; i++)
            {
                _baseClearance[i] = 1;
            }

            GameObject[] obstacles = PathfinderObstacleScope.GetActiveObstacleObjects(Level);
            for (int i = 0; i < obstacles.Length; i++)
            {
                Obstacle obstacle = obstacles[i].GetComponent<Obstacle>();
                if (!ShouldBakeStaticObstacle(obstacle))
                {
                    continue;
                }

                int[][] points = GetObstaclePoints(obstacle, 0, 0);
                if (obstacle.MapPointsIndex >= 0 && obstacle.MapPointsIndex < ObstaclePoints[0].Count)
                {
                    ObstaclePoints[0][obstacle.MapPointsIndex] = points;
                }

                for (int pointIndex = 0; pointIndex < points.Length; pointIndex++)
                {
                    int x = points[pointIndex][0];
                    int y = points[pointIndex][1];
                    if (x >= 0 && x < Width && y >= 0 && y < Height)
                    {
                        _baseClearance[ToIndex(x, y)] = 0;
                    }
                }
            }

            CalculateClearance(_baseClearance, int.MaxValue);
            _staticConnectivityByClearance.Clear();
            _staticSignedClearance = BuildStaticSignedClearance(_baseClearance);
            SyncNodeClearanceFromBase();
            Array.Copy(_baseClearance, _dynamicClearance, _totalNodes);
            for (int i = 0; i < ConfigData.MaxThreads; i++)
            {
                if (_threadClearance[i] != null)
                    Array.Copy(_baseClearance, _threadClearance[i], _totalNodes);
            }
            _staticObstacleLayerDirty = false;
            _dynamicLayerFrame = Level.ActivateCollisionAsteroids ? -1 : StaticDynamicLayerFrame;
        }
    }
}
