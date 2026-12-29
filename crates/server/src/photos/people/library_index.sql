-- Only named, visible people. A person can have several faces in one image.
SELECT p.id, array_agg(DISTINCT f.asset_id ORDER BY f.asset_id)
FROM persons p
JOIN faces f ON f.person_id = p.id
JOIN assets ON assets.id = f.asset_id
WHERE p.merged_into IS NULL AND NOT p.hidden AND p.display_name IS NOT NULL
  AND NOT assets.archived AND NOT assets.locked AND assets.trashed_at IS NULL
GROUP BY p.id ORDER BY p.face_count DESC, coalesce(p.is_me, false) DESC, p.id
