use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{
    entity::EntityType,
    item::Item,
    sound::{Sound, SoundCategory},
    tag,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::lerp;

use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::{
    Entity, EntityBase,
    ai::behavior::fleeing::{self, Flee},
    ai::goal::{
        creeper_ignite::CreeperIgniteGoal, look_around::RandomLookAroundGoal,
        look_at_entity::LookAtEntityGoal, melee_attack::MeleeAttackGoal, revenge::RevengeGoal,
        swim::SwimGoal, wander_around::WanderAroundGoal,
    },
    ai::target_match::TargetMatch,
    area_effect_cloud::AreaEffectCloudEntity,
    lightning::LightningBoltEntity,
    mob::{Mob, MobEntity},
    player::Player,
};

const DEFAULT_FUSE_TIME: i32 = 30;
const DEFAULT_EXPLOSION_RADIUS: i32 = 3;

const CREEPER_CLOUD_DURATION: i32 = 300;
const CREEPER_CLOUD_RADIUS: f32 = 2.5;
const CREEPER_CLOUD_REAPPLICATION_DELAY: i32 = 20;
const CREEPER_CLOUD_WAIT_TIME: i32 = 10;
const CREEPER_CLOUD_RADIUS_ON_USE: f32 = -0.5;
const CREEPER_PRIMED_PITCH: f32 = 0.5;

const CREEPER_FLEES: &[Flee] = &[
    Flee::new(3, TargetMatch::Type(&EntityType::OCELOT), 6.0, 1.0, 1.2),
    Flee::new(3, TargetMatch::Type(&EntityType::CAT), 6.0, 1.0, 1.2),
];

const CREEPER_HUNTS: &[Hunt] = &[Hunt::new(1, TargetMatch::Type(&EntityType::PLAYER), true)];

pub struct CreeperEntity {
    pub mob_entity: MobEntity,
    pub fuse_speed: AtomicI32,
    pub current_fuse_time: AtomicI32,
    pub last_fuse_time: AtomicI32,
    pub fuse_time: AtomicI32,
    pub explosion_radius: AtomicI32,
    pub ignited: AtomicBool,
    pub charged: AtomicBool,
    pub dropped_skulls: AtomicBool,
}

impl CreeperEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let entity = Self {
            mob_entity,
            fuse_speed: AtomicI32::new(-1),
            current_fuse_time: AtomicI32::new(0),
            last_fuse_time: AtomicI32::new(0),
            fuse_time: AtomicI32::new(DEFAULT_FUSE_TIME),
            explosion_radius: AtomicI32::new(DEFAULT_EXPLOSION_RADIUS),
            ignited: AtomicBool::new(false),
            charged: AtomicBool::new(false),
            dropped_skulls: AtomicBool::new(false),
        };
        let mob_arc = Arc::new(entity);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;
            let target_selector = &mob_arc.mob_entity.target_selector;

            goal_selector.add_goal(1, Box::new(SwimGoal::default()));
            goal_selector.add_goal(
                2,
                Box::new(CreeperIgniteGoal::new(Arc::downgrade(&mob_arc))),
            );
            fleeing::apply(goal_selector, CREEPER_FLEES);
            goal_selector.add_goal(4, Box::new(MeleeAttackGoal::new(1.0, false)));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::water_avoiding(0.8)));

            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(6, Box::new(RandomLookAroundGoal::default()));

            hunting::apply(target_selector, &mob_arc.mob_entity, CREEPER_HUNTS);
            target_selector.add_goal(2, Box::new(RevengeGoal::new(true)));
        };

        mob_arc
    }

    pub fn set_fuse_speed(&self, speed: i32) {
        let current = self.fuse_speed.load(Ordering::Relaxed);
        if current == speed {
            return;
        }
        self.fuse_speed.store(speed, Ordering::Relaxed);
        self.mob_entity
            .living_entity
            .entity
            .set_synced_data(pumpkin_data::tracked_data::creeper::FUSE_ID, VarInt(speed));
    }

    fn spawn_lingering_cloud(&self) {
        let living = &self.mob_entity.living_entity;
        let entity = &living.entity;

        let effects: Vec<(
            &'static pumpkin_data::effect::StatusEffect,
            i32,
            u8,
            bool,
            bool,
            bool,
        )> = {
            let map = living
                .active_effects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.iter()
                .map(|(effect, active)| {
                    (
                        *effect,
                        active.duration,
                        active.amplifier,
                        active.ambient,
                        active.show_particles,
                        active.show_icon,
                    )
                })
                .collect()
        };

        if effects.is_empty() {
            return;
        }

        let world = entity.world.load();
        let pos = entity.pos.load();

        let cloud_entity = Entity::from_uuid(
            uuid::Uuid::new_v4(),
            world.clone(),
            pos,
            &EntityType::AREA_EFFECT_CLOUD,
        );

        let cloud = AreaEffectCloudEntity::create(
            cloud_entity,
            ItemStack::new(0, &Item::GLASS_BOTTLE),
            effects,
            CREEPER_CLOUD_DURATION,
            CREEPER_CLOUD_RADIUS,
            CREEPER_CLOUD_REAPPLICATION_DELAY,
            CREEPER_CLOUD_WAIT_TIME,
            CREEPER_CLOUD_RADIUS_ON_USE,
            0,
        );

        let _ = world.spawn_entity(cloud);
    }

    pub fn explode(&self) {
        let entity = &self.mob_entity.living_entity.entity;
        let radius = self.explosion_radius.load(Ordering::Relaxed) as f32;
        let multiplier = if self.charged.load(Ordering::Relaxed) {
            2.0
        } else {
            1.0
        };
        self.mob_entity
            .living_entity
            .dead
            .store(true, Ordering::Relaxed);
        let world = entity.world.load();
        let pos = entity.pos.load();

        world.explode_from(
            self,
            pos,
            radius * multiplier,
            crate::world::ExplosionInteraction::Mob,
        );

        self.spawn_lingering_cloud();

        self.mob_entity
            .living_entity
            .trigger_on_death_mob_effects(&pumpkin_data::damage::DamageType::EXPLOSION);

        entity.remove();
    }
}

impl Mob for CreeperEntity {
    fn cause_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f32,
        damage_modifier: f32,
    ) -> bool {
        let damaged =
            self.mob_entity
                .living_entity
                .cause_fall_damage(caller, fall_distance, damage_modifier);
        let max_swell = self.fuse_time.load(Ordering::Relaxed) - 5;
        let swell = self.current_fuse_time.load(Ordering::Relaxed) + (fall_distance * 1.5) as i32;
        self.current_fuse_time
            .store(swell.min(max_swell), Ordering::Relaxed);
        damaged
    }

    fn mob_write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_bool("powered", self.charged.load(Ordering::Relaxed));
        nbt.put_short("Fuse", self.fuse_time.load(Ordering::Relaxed) as i16);
        nbt.put_byte(
            "ExplosionRadius",
            self.explosion_radius.load(Ordering::Relaxed) as i8,
        );
        nbt.put_bool("ignited", self.ignited.load(Ordering::Relaxed));
    }

    fn mob_read_nbt(&self, nbt: &NbtCompound) {
        if let Some(powered) = nbt.get_bool("powered") {
            self.charged.store(powered, Ordering::Relaxed);
            if powered {
                self.mob_entity
                    .living_entity
                    .entity
                    .set_synced_data(pumpkin_data::tracked_data::creeper::CHARGED, true);
            }
        }
        if let Some(fuse) = nbt.get_short("Fuse") {
            self.fuse_time.store(i32::from(fuse), Ordering::Relaxed);
        }
        if let Some(radius) = nbt.get_byte("ExplosionRadius") {
            self.explosion_radius
                .store(i32::from(radius), Ordering::Relaxed);
        }
        if let Some(ignited) = nbt.get_bool("ignited")
            && ignited
        {
            self.set_ignited(true);
        }
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn mob_metadata(&self) -> Option<crate::entity::mob::MobMetadata> {
        let mut meta = crate::entity::mob::MobMetadata::new();
        if self.is_charged() {
            meta = meta.charged(true);
        }
        if self.is_ignited() {
            meta = meta.ignited(true);
        }
        let fuse = self.fuse_speed.load(Ordering::Relaxed);
        if fuse != -1 {
            meta = meta.fuse_speed(fuse);
        }
        Some(meta)
    }

    fn mob_on_lightning_strike(&self, caller: &dyn EntityBase, lightning: &LightningBoltEntity) {
        self.charged.store(true, Ordering::Relaxed);
        self.mob_entity
            .living_entity
            .entity
            .set_synced_data(pumpkin_data::tracked_data::creeper::CHARGED, true);
        self.mob_entity
            .living_entity
            .on_lightning_strike(caller, lightning);
    }

    fn mob_tick(&self, _caller: &dyn EntityBase) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() {
            return;
        }

        self.last_fuse_time.store(
            self.current_fuse_time.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );

        if self.ignited.load(Ordering::Relaxed) {
            self.set_fuse_speed(1);
        }

        let fuse_speed = self.fuse_speed.load(Ordering::Relaxed);
        let current = self.current_fuse_time.load(Ordering::Relaxed);

        if fuse_speed > 0 && current == 0 {
            let world = entity.world.load();
            let pos = entity.pos.load();
            world.play_sound_fine(
                Sound::EntityCreeperPrimed,
                SoundCategory::Hostile,
                &pos,
                1.0,
                CREEPER_PRIMED_PITCH,
            );

            world.emit_game_event_with_context(
                "minecraft:prime_fuse",
                pos,
                &crate::world::game_event::GameEventContext {
                    source_entity: Some(entity as &dyn EntityBase),
                },
            );
        }

        let fuse_time = self.fuse_time.load(Ordering::Relaxed);
        let new_fuse = (current + fuse_speed).max(0);
        self.current_fuse_time.store(new_fuse, Ordering::Relaxed);

        if new_fuse >= fuse_time {
            self.current_fuse_time.store(fuse_time, Ordering::Relaxed);
            self.explode();
        }
    }

    fn mob_interact(&self, player: &Arc<Player>, item_stack: &mut ItemStack) -> bool {
        let is_igniter = tag::Item::MINECRAFT_CREEPER_IGNITERS
            .1
            .contains(&item_stack.item.id);
        if !is_igniter {
            return self
                .mob_entity
                .mob_interact(player, item_stack, self.can_be_leashed());
        }

        let entity = &self.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let pos = entity.pos.load();

        let sound = if item_stack.item.id == Item::FIRE_CHARGE.id {
            Sound::ItemFirechargeUse
        } else {
            Sound::ItemFlintandsteelUse
        };

        world.play_sound_fine(
            sound,
            SoundCategory::Hostile,
            &pos,
            1.0,
            rand::random::<f32>() * 0.4 + 0.8,
        );

        self.set_ignited(true);

        if player.gamemode.load() != pumpkin_util::GameMode::Creative {
            if item_stack.is_damageable() {
                let _ = item_stack.damage_item(1);
            } else {
                let _ = item_stack.split(1);
            }
        }

        true
    }

    fn do_hurt_target(&self, _target: &dyn EntityBase) -> bool {
        true
    }

    fn get_max_fall_distance(&self) -> i32 {
        let target = self.mob_entity.get_target();
        if target.is_none() {
            return self
                .mob_entity
                .living_entity
                .get_comfortable_fall_distance(0.0);
        }
        let health = self.mob_entity.living_entity.health.load();
        self.mob_entity
            .living_entity
            .get_comfortable_fall_distance(health - 1.0)
    }

    fn apply_mob_target(&self, target: Option<Arc<dyn EntityBase>>) {
        if let Some(ref target) = target
            && target.get_entity().entity_type.id == EntityType::GOAT.id
        {
            return;
        }
        self.get_mob_entity().set_target(target);
    }

    fn killed_entity(&self, killed: &dyn EntityBase) -> bool {
        if self.charged.load(Ordering::Relaxed)
            && !self.dropped_skulls.load(Ordering::Relaxed)
            && Mob::should_drop_loot(self)
        {
            let world = self.mob_entity.living_entity.entity.world.load();
            if let Some(loot_table) = world.get_loot_table("minecraft:charged_creeper/root") {
                let seed = rand::random::<i64>();
                let pos = killed.get_entity().block_pos.load();
                let params = crate::world::loot::LootContextParameters {
                    world: Some(world.as_ref()),
                    this_entity: Some(killed),
                    position: Some(killed.get_entity().pos.load()),
                    ..Default::default()
                };
                let stacks =
                    crate::world::loot::generate_loot_from_handle(&loot_table, seed, &params);
                if !stacks.is_empty() {
                    self.dropped_skulls.store(true, Ordering::Relaxed);
                    for stack in stacks {
                        world.drop_stack(&pos, stack);
                    }
                }
            }
        }
        true
    }
}

impl CreeperEntity {
    pub fn is_charged(&self) -> bool {
        self.charged.load(Ordering::Relaxed)
    }

    pub fn set_charged(&self, charged: bool) {
        self.charged.store(charged, Ordering::Relaxed);
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_synced_data(pumpkin_data::tracked_data::creeper::CHARGED, charged);
        if let Some(meta) = self.mob_metadata() {
            entity.send_bedrock_actor_data(&meta.to_bedrock_actor_data());
        }
    }

    pub fn is_ignited(&self) -> bool {
        self.ignited.load(Ordering::Relaxed)
    }

    pub fn set_ignited(&self, ignited: bool) {
        self.ignited.store(ignited, Ordering::Relaxed);
        let entity = &self.mob_entity.living_entity.entity;
        entity.set_synced_data(pumpkin_data::tracked_data::creeper::IS_IGNITED, ignited);
        if let Some(meta) = self.mob_metadata() {
            entity.send_bedrock_actor_data(&meta.to_bedrock_actor_data());
        }
    }

    pub fn get_fuse(&self) -> i32 {
        self.fuse_time.load(Ordering::Relaxed)
    }

    pub fn set_fuse(&self, fuse: i32) {
        self.fuse_time.store(fuse, Ordering::Relaxed);
    }

    pub fn get_explosion_radius(&self) -> i32 {
        self.explosion_radius.load(Ordering::Relaxed)
    }

    pub fn set_explosion_radius(&self, radius: i32) {
        self.explosion_radius.store(radius, Ordering::Relaxed);
    }

    pub fn get_swelling(&self, partial_tick: f32) -> f32 {
        let old_swell = self.last_fuse_time.load(Ordering::Relaxed) as f32;
        let swell = self.current_fuse_time.load(Ordering::Relaxed) as f32;
        let max_swell = self.fuse_time.load(Ordering::Relaxed) as f32;

        lerp(partial_tick, old_swell, swell) / (max_swell - 2.0)
    }
}
