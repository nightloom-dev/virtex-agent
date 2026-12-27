//! `Disk` и `Point`.

use std::collections::BTreeSet;

use tonic::{Request, Response, Status};
use virtax_cluster_proto::Placed;
use virtax_control_api::cluster::{self as events, event::What};
use virtax_control_api::disk::{self as disks, disk_server::Disk as Disks};
use virtax_control_api::point::{self as points, point_server::Point as Points};
use virtax_machine::proto::{self as model, Disk, Point, not_ready};

use crate::{Api, CONTROL, State, WORKERS, describe, matches, now, refusal};

/// `PATH` образа, увиденный на virtax 0.1.18 в эмуляции.
const IMAGE_PATH: &str = "/usr/local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Меньше слой диска в пуле не бывает: один сегмент.
const SEGMENT: u64 = 64 << 20;

impl State {
    /// Сколько пула держат слои дисков: общий у копий слой считается раз, уходит он с последним из своих дисков.
    pub(crate) fn pool_used(&self) -> u64 {
        let layers: BTreeSet<u64> = self.layers.values().flatten().copied().collect();
        layers.len() as u64 * SEGMENT
    }

    fn disk(&self, id: &str) -> Result<&Disk, Status> {
        self.disks.get(id).ok_or_else(|| refusal::no_disk(id))
    }

    fn point(&mut self, id: &str) -> Result<&mut Point, Status> {
        self.points.get_mut(id).ok_or_else(|| refusal::no_point(id))
    }

    /// Новый диск. Готовым появляется только копия без задержки.
    fn new_disk(&mut self, mut disk: Disk, described: Option<model::Described>) -> Disk {
        describe(&mut disk.name, &mut disk.labels, &mut disk.tags, described);
        (disk.id, disk.made) = (self.new_id("dsk"), now());
        self.disks.insert(disk.id.clone(), disk.clone());
        // Своё содержимое; копия тут же берёт его у источника.
        self.ids += 1;
        self.contents.insert(disk.id.clone(), self.ids);
        self.happen(What::DiskCreated(events::DiskCreated { disk: disk.id.clone() }));
        disk
    }

    /// Диск записан в пул, если его за это время не удалили и он не провален.
    fn ready_disk(&mut self, id: &str) {
        let Some(disk) = self.disks.get_mut(id).filter(|disk| disk.failed.is_none()) else { return };
        disk.ready = true;
        self.happen(What::DiskReady(events::DiskReady { disk: id.to_owned() }));
    }

    pub(crate) fn fail_disk(&mut self, id: &str, why: &str) -> Result<(), Status> {
        let disk = self.disks.get_mut(id).ok_or_else(|| refusal::no_disk(id))?;
        if disk.ready {
            return Err(Status::failed_precondition("диск уже готов"));
        }
        disk.failed = Some(why.to_owned());
        Ok(())
    }

    fn copy(&mut self, request: disks::CopyRequest) -> Result<Disk, Status> {
        let source = self.disk(&request.disk)?;
        if let Some(why) = &source.failed {
            return Err(refusal::never_ready(&source.id, why));
        }
        if !source.ready {
            return Err(refusal::not_ready(not_ready::What::Disk(source.id.clone())));
        }
        // Имя копии не переходит, метки и теги переходят. Готовая в ответе, события `DiskReady` о ней нет.
        let ready = self.delays.copy.is_zero();
        let copy = Disk { name: String::new(), frozen: false, ready, ..source.clone() };
        let copy = self.new_disk(copy, request.described);
        // Диск, с которым работает машина, копия замораживает: у источника слоем больше. Закрытый — нет.
        let open = self.user(&request.disk).is_some_and(|machine| self.memory.contains_key(machine));
        let layers = if open { Some(self.freeze(&request.disk)) } else { self.layers.get(&request.disk).cloned() };
        if let Some(layers) = layers {
            self.layers.insert(copy.id.clone(), layers);
        }
        self.carry(&request.disk, &copy.id);
        Ok(copy)
    }

    /// Замораживает верхний слой диска и отдаёт всю замороженную цепочку.
    fn freeze(&mut self, disk: &str) -> Vec<u64> {
        self.ids += 1;
        let layers = self.layers.entry(disk.to_owned()).or_default();
        layers.push(self.ids);
        layers.clone()
    }

    /// У `to` то же содержимое, что у `from`.
    pub(crate) fn carry(&mut self, from: &str, to: &str) {
        if let Some(&content) = self.contents.get(from) {
            self.contents.insert(to.to_owned(), content);
        }
    }

    fn remove_disk(&mut self, id: &str) -> Result<disks::RemoveAnswer, Status> {
        self.disk(id)?;
        if let Some(machine) = self.user(id) {
            return Err(refusal::disk_in_use(id, machine));
        }
        if let Some(point) = self.points.values().find(|p| p.disks.iter().any(|d| d.disk == id)) {
            return Err(refusal::disk_held(id, &point.id));
        }
        self.disks.remove(id);
        self.layers.remove(id);
        self.contents.remove(id);
        self.happen(What::DiskRemoved(events::DiskRemoved { disk: id.to_owned() }));
        Ok(disks::RemoveAnswer { removed: id.to_owned() })
    }

    /// Снимок: замороженные копии всех блоков и точка, которая ещё не готова.
    pub(crate) fn capture(&mut self, machine: &Placed, described: Option<model::Described>) -> Point {
        let mut point = Point {
            id: self.new_id("pnt"),
            of: machine.id.clone(),
            shape: machine.shape.clone(),
            labels: machine.labels.clone(),
            tags: machine.tags.clone(),
            inside: machine.inside.clone(),
            made: now(),
            ..Point::default()
        };
        describe(&mut point.name, &mut point.labels, &mut point.tags, described);
        let mut happened = Vec::new();
        for device in machine.shape.iter().flat_map(|shape| &shape.devices) {
            let Some(model::device::Kind::Block(block)) = &device.kind else { continue };
            let Some(source) = self.disks.get(&block.disk).cloned() else { continue };
            // Замороженный диск не несёт ни имени, ни меток исходного.
            let frozen = Disk {
                id: self.new_id("dsk"),
                frozen: true,
                ready: false,
                made: now(),
                name: String::new(),
                labels: Default::default(),
                tags: Vec::new(),
                ..source
            };
            // Слой замораживается, даже если на диск не писали.
            let layers = self.freeze(&block.disk);
            self.layers.insert(frozen.id.clone(), layers);
            point.disks.push(model::PointDisk { name: block.name.clone(), disk: frozen.id.clone() });
            happened.push(What::DiskCreated(events::DiskCreated { disk: frozen.id.clone() }));
            self.disks.insert(frozen.id.clone(), frozen);
        }
        self.points.insert(point.id.clone(), point.clone());
        // Диски в коммите раньше точки, и при удалении тоже.
        happened.push(What::PointCaptured(events::PointCaptured { point: point.id.clone(), of: point.of.clone() }));
        self.happen_together(happened);
        point
    }

    /// Всё готово: точка и её диски.
    pub(crate) fn ready_point(&mut self, id: &str) {
        let Some(point) = self.points.get_mut(id) else { return };
        point.ready = true;
        let (of, held) = (point.of.clone(), point.disks.clone());
        for held in held {
            self.ready_disk(&held.disk);
        }
        self.happen(What::PointReady(events::PointReady { point: id.to_owned(), of }));
    }

    /// Неготовые точки машины не станут готовыми никогда.
    pub(crate) fn fail_points(&mut self, of: &str, why: &str) {
        let mut failed = Vec::new();
        let unready = self.points.values_mut().filter(|p| p.of == of && !p.ready && p.failed.is_none());
        for point in unready.filter(|p| !self.faults.outliving.contains(&p.id)) {
            point.failed = Some(why.to_owned());
            for held in &point.disks {
                if let Some(disk) = self.disks.get_mut(&held.disk) {
                    disk.failed = Some(why.to_owned());
                }
            }
            failed.push(point.id.clone());
        }
        for point in failed {
            self.happen(What::PointFailed(events::PointFailed { point, of: of.to_owned(), why: why.to_owned() }));
        }
        self.explain_layers(of);
    }

    fn pin(&mut self, id: &str, on: Vec<String>) -> Result<Point, Status> {
        let point = self.point(id)?;
        if let Some(why) = &point.failed {
            return Err(refusal::point_failed(id, why));
        }
        if !point.ready {
            return Err(refusal::not_ready(not_ready::What::Point(id.to_owned())));
        }
        if let Some(name) = on.iter().find(|name| !WORKERS.contains(&name.as_str())) {
            return Err(if name == CONTROL { refusal::not_worker(name) } else { refusal::no_node(name) });
        }
        // `to` есть, только когда воркеры названы.
        let to = on.clone();
        let on = if on.is_empty() { WORKERS.map(str::to_owned).to_vec() } else { on };
        let workers = u32::try_from(on.len()).unwrap_or(u32::MAX);
        point.pinned = Some(model::Pinned { to, on, workers, waiting: None });
        Ok(point.clone())
    }

    fn remove_point(&mut self, id: &str) -> Result<points::RemoveAnswer, Status> {
        let point = self.points.remove(id).ok_or_else(|| refusal::no_point(id))?;
        self.snapshots.remove(id);
        self.faults.kept.remove(id);
        let mut happened = Vec::new();
        for held in point.disks {
            self.disks.remove(&held.disk);
            self.layers.remove(&held.disk);
            self.contents.remove(&held.disk);
            happened.push(What::DiskRemoved(events::DiskRemoved { disk: held.disk }));
        }
        happened.push(What::PointRemoved(events::PointRemoved { point: point.id, of: point.of.clone() }));
        self.happen_together(happened);
        self.explain_layers(&point.of);
        Ok(points::RemoveAnswer { removed: id.to_owned() })
    }
}

#[tonic::async_trait]
impl Disks for Api {
    async fn create(&self, request: Request<disks::CreateRequest>) -> Result<Response<Disk>, Status> {
        let request = request.into_inner();
        let disk = Disk { size: request.size, ..Disk::default() };
        let delay = self.0.lock().delays.empty;
        let disk = self.0.change(|state| state.new_disk(disk, request.described));
        let id = disk.id.clone();
        self.0.later(delay, move |state| state.ready_disk(&id));
        Ok(Response::new(disk))
    }

    async fn from_image(&self, request: Request<disks::FromImageRequest>) -> Result<Response<Disk>, Status> {
        let request = request.into_inner();
        let name = request.image.rsplit('/').next().unwrap_or_default().split(':').next().unwrap_or_default();
        let says = model::ImageSays {
            command: vec![format!("/usr/bin/{name}")],
            image: request.image.clone(),
            args: vec![name.to_owned()],
            env: [("PATH".to_owned(), IMAGE_PATH.to_owned())].into(),
            workdir: Some("/".to_owned()),
            ..model::ImageSays::default()
        };
        // Размер и `says` диска из образа известны, только когда он готов.
        let disk = Disk::default();
        let delay = self.0.lock().delays.image;
        let disk = self.0.change(|state| state.new_disk(disk, request.described));
        let id = disk.id.clone();
        self.0.later(delay, move |state| {
            if let Some(disk) = state.disks.get_mut(&id) {
                (disk.size, disk.says) = (10 << 30, Some(says));
            }
            state.ready_disk(&id);
        });
        Ok(Response::new(disk))
    }

    async fn copy(&self, request: Request<disks::CopyRequest>) -> Result<Response<Disk>, Status> {
        let delay = self.0.lock().delays.copy;
        let copy = self.0.change(|state| state.copy(request.into_inner()))?;
        if !copy.ready {
            let id = copy.id.clone();
            self.0.later(delay, move |state| state.ready_disk(&id));
        }
        Ok(Response::new(copy))
    }

    async fn get(&self, request: Request<disks::GetRequest>) -> Result<Response<Disk>, Status> {
        let disk = self.0.lock().disk(&request.into_inner().disk)?.clone();
        Ok(Response::new(disk))
    }

    async fn list(&self, request: Request<disks::ListRequest>) -> Result<Response<disks::ListAnswer>, Status> {
        let asked = request.into_inner();
        let state = self.0.lock();
        let disks = state.disks.values().filter(|d| {
            asked.frozen.is_none_or(|frozen| d.frozen == frozen)
                && (asked.unused != Some(true) || state.user(&d.id).is_none())
                && matches(asked.matching.as_ref(), &d.name, &d.labels, &d.tags)
        });
        Ok(Response::new(disks::ListAnswer { disks: disks.cloned().collect() }))
    }

    async fn ready(&self, request: Request<disks::ReadyRequest>) -> Result<Response<Disk>, Status> {
        let id = request.into_inner().disk;
        let settled = |state: &State| state.disk(&id).map(|d| (d.ready || d.failed.is_some()).then(|| d.clone()));
        self.0.clone().wait(settled).await.map(Response::new)
    }

    async fn remove(&self, request: Request<disks::RemoveRequest>) -> Result<Response<disks::RemoveAnswer>, Status> {
        self.0.change(|state| state.remove_disk(&request.into_inner().disk)).map(Response::new)
    }
}

#[tonic::async_trait]
impl Points for Api {
    async fn get(&self, request: Request<points::GetRequest>) -> Result<Response<Point>, Status> {
        let point = self.0.lock().point(&request.into_inner().point)?.clone();
        Ok(Response::new(point))
    }

    async fn list(&self, request: Request<points::ListRequest>) -> Result<Response<points::ListAnswer>, Status> {
        let asked = request.into_inner();
        let state = self.0.lock();
        let points = state.points.values().filter(|p| {
            asked.of.as_ref().is_none_or(|of| p.of == *of)
                && matches(asked.matching.as_ref(), &p.name, &p.labels, &p.tags)
        });
        Ok(Response::new(points::ListAnswer { points: points.cloned().collect() }))
    }

    async fn update(&self, request: Request<points::UpdateRequest>) -> Result<Response<Point>, Status> {
        let request = request.into_inner();
        let point = self.0.change(|state| {
            let point = state.point(&request.point)?;
            describe(&mut point.name, &mut point.labels, &mut point.tags, request.described);
            Ok::<_, Status>(point.clone())
        })?;
        Ok(Response::new(point))
    }

    async fn ready(&self, request: Request<points::ReadyRequest>) -> Result<Response<Point>, Status> {
        let id = request.into_inner().point;
        let settled = |state: &State| {
            let point = state.points.get(&id).ok_or_else(|| refusal::no_point(&id))?;
            Ok((point.ready || point.failed.is_some()).then(|| point.clone()))
        };
        self.0.clone().wait(settled).await.map(Response::new)
    }

    async fn pin(&self, request: Request<points::PinRequest>) -> Result<Response<Point>, Status> {
        let request = request.into_inner();
        self.0.change(|state| state.pin(&request.point, request.on)).map(Response::new)
    }

    async fn unpin(&self, request: Request<points::UnpinRequest>) -> Result<Response<Point>, Status> {
        let id = request.into_inner().point;
        let point = self.0.change(|state| {
            let point = state.point(&id)?;
            point.pinned = None;
            Ok::<_, Status>(point.clone())
        })?;
        Ok(Response::new(point))
    }

    async fn remove(&self, request: Request<points::RemoveRequest>) -> Result<Response<points::RemoveAnswer>, Status> {
        let removed = self.0.change(|state| {
            let removed = state.remove_point(&request.into_inner().point)?;
            self.0.merge(state);
            Ok::<_, Status>(removed)
        })?;
        Ok(Response::new(removed))
    }
}
