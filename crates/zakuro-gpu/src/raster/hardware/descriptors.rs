//! what draws and dispatches read, pushed into the command buffer where the GPU does that,
//! and written into sets of the batch's own where it doesn't

use ash::vk;

use super::hasher::QuickMap;
use super::vk_error;

/// the sets made at a time, making one is slow on some drivers, so batches reuse them
const BLOCK: usize = 256;

pub(super) enum Descriptors {
    Pushed(ash::khr::push_descriptor::Device),
    Sets(Sets),
}

#[derive(Default)]
pub(super) struct Sets {
    pools: Vec<vk::DescriptorPool>,
    /// every command buffer's sets of a layout, and how many of them its batch has used
    made: QuickMap<(vk::CommandBuffer, vk::DescriptorSetLayout), (Vec<vk::DescriptorSet>, usize)>,
}

/// what a pipeline's bindings are set thru
#[derive(Clone, Copy)]
pub(super) struct Bindings {
    pub(super) point: vk::PipelineBindPoint,
    pub(super) layout: vk::PipelineLayout,
    pub(super) set_layout: vk::DescriptorSetLayout,
}

impl Descriptors {
    pub(super) fn new(instance: &ash::Instance, device: &ash::Device, pushes: bool) -> Descriptors {
        match pushes {
            true => Descriptors::Pushed(ash::khr::push_descriptor::Device::new(instance, device)),
            false => Descriptors::Sets(Sets::default()),
        }
    }

    /// what the set layouts used w/ this are made w/
    pub(super) fn layout_flags(&self) -> vk::DescriptorSetLayoutCreateFlags {
        match self {
            Descriptors::Pushed(_) => vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR,
            Descriptors::Sets(_) => vk::DescriptorSetLayoutCreateFlags::empty(),
        }
    }

    /// does a binding left out of the writes keep what it was last given
    pub(super) fn keeps(&self) -> bool {
        matches!(self, Descriptors::Pushed(_))
    }

    /// gives a command buffer the GPU is done w/ its sets back, b4 it's recorded again
    pub(super) fn restart(&mut self, commands: vk::CommandBuffer) {
        if let Descriptors::Sets(sets) = self {
            for (_, (_, used)) in sets.made.iter_mut().filter(|((owner, _), _)| *owner == commands) {
                *used = 0;
            }
        }
    }

    /// has what's recorded next read what the writes name
    /// safe when the command buffer is being recorded and the writes fit the bindings' layout
    pub(super) unsafe fn set(
        &mut self,
        device: &ash::Device,
        commands: vk::CommandBuffer,
        bindings: Bindings,
        writes: &[vk::WriteDescriptorSet],
    ) -> Result<(), String> {
        match self {
            Descriptors::Pushed(push) => unsafe { push.cmd_push_descriptor_set(commands, bindings.point, bindings.layout, 0, writes) },
            Descriptors::Sets(sets) => unsafe {
                let set = sets.next(device, commands, bindings.set_layout)?;
                let writes: Vec<_> = writes.iter().map(|write| write.dst_set(set)).collect();
                device.update_descriptor_sets(&writes, &[]);
                device.cmd_bind_descriptor_sets(commands, bindings.point, bindings.layout, 0, &[set], &[]);
            },
        }
        Ok(())
    }

    /// safe when the GPU is done w/ every command buffer
    pub(super) unsafe fn destroy(&mut self, device: &ash::Device) {
        if let Descriptors::Sets(sets) = self {
            for pool in sets.pools.drain(..) {
                unsafe { device.destroy_descriptor_pool(pool, None) };
            }
            sets.made.clear();
        }
    }
}

impl Sets {
    /// a set the command buffer hasn't used since it was restarted
    unsafe fn next(&mut self, device: &ash::Device, commands: vk::CommandBuffer, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet, String> {
        let (sets, used) = self.made.entry((commands, layout)).or_default();
        if *used == sets.len() {
            let pool = unsafe { create_pool(device) }?;
            self.pools.push(pool);
            let layouts = [layout; BLOCK];
            let info = vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts);
            sets.extend(unsafe { device.allocate_descriptor_sets(&info) }.map_err(vk_error("allocate descriptor sets"))?);
        }
        *used += 1;
        Ok(sets[*used - 1])
    }
}

/// a pool for a block of sets of the draws' layout, the one w/ the most bindings
unsafe fn create_pool(device: &ash::Device) -> Result<vk::DescriptorPool, String> {
    let sizes = [
        (vk::DescriptorType::COMBINED_IMAGE_SAMPLER, 3),
        (vk::DescriptorType::UNIFORM_BUFFER, 1),
        (vk::DescriptorType::STORAGE_BUFFER, 4),
        (vk::DescriptorType::STORAGE_IMAGE, 2),
    ]
    .map(|(kind, each)| vk::DescriptorPoolSize { ty: kind, descriptor_count: each * BLOCK as u32 });
    let info = vk::DescriptorPoolCreateInfo::default().max_sets(BLOCK as u32).pool_sizes(&sizes);
    unsafe { device.create_descriptor_pool(&info, None) }.map_err(vk_error("create a descriptor pool"))
}
