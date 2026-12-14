//! Recipe command surface: CRUD for the catalog, credential-level recipe
//! generation, template derivation, intent matching, parameter coverage,
//! outcome tallies and suggestion telemetry.
//!
//! Recipe execution, versioning, persona links and the Stage E.2 adoption
//! pipeline were retired 2026-12-08: no screen, hook or script invoked them.
//! The shipped adoption path writes a charter (`mint_recipe_charter` in
//! `commands::core::responsibilities`), not a `persona_recipe_links` row. The
//! `persona_recipe_links` and `recipe_versions` tables stay in the schema;
//! `delete_recipe` still cascades into both.

pub mod crud;
pub mod recipe_derivation;
pub mod recipe_generation;
pub mod recipe_match;
pub mod recipe_outcomes;
pub mod recipe_parameter_coverage;
pub mod recipe_suggestion_log;
